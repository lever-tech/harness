//! Time as a value: a mark on the run's own clock, and a wall-clock instant,
//! both in whole milliseconds, and the calendar day an instant falls on.
//! Reading a clock, sleeping, and scheduling are the host's.
use serde::{Deserialize, Serialize};
use std::fmt;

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
/// `started` and `done` carry. Zero, for a time before 1970. A wall clock is
/// set by whoever owns the machine, so one instant less another is a hint
/// and never a measurement: a duration is the difference of two [`Moment`]s.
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
    /// This instant moved later by `ms`: when what lasts that long ends.
    pub const fn after(self, ms: u64) -> Self {
        Self(self.0.saturating_add(ms))
    }
    /// This instant moved earlier by `ms`, and no earlier than 1970.
    pub const fn before(self, ms: u64) -> Self {
        Self(self.0.saturating_sub(ms))
    }
    /// The milliseconds from `earlier` to this instant: zero if it is the
    /// later one, as a clock set back makes it.
    pub const fn since(self, earlier: Self) -> u64 {
        self.0.saturating_sub(earlier.0)
    }
    /// What a clock on a wall `offset_seconds` east of UTC shows at this
    /// instant: no timezone of the host is asked.
    pub fn civil(self, offset_seconds: i32) -> Civil {
        // A u64 of milliseconds is under 2^54 seconds: the sum fits.
        let local = (self.0 / 1000) as i64 + i64::from(offset_seconds);
        let of_day = local.rem_euclid(SECONDS_PER_DAY) as u32;

        Civil {
            day: Day::of_epoch(local.div_euclid(SECONDS_PER_DAY)),
            hour: of_day / 3600,
            minute: of_day % 3600 / 60,
            second: of_day % 60,
        }
    }
}

const SECONDS_PER_DAY: i64 = 86_400;

/// A day of the Gregorian calendar, run back before it was adopted. One that
/// no calendar has, the 30th of February, is never made. It is said as
/// `2027-01-31`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Day {
    year: i64,
    month: u32,
    day: u32,
}
impl Day {
    /// The day `day` of `month` of `year`, where that month has such a day.
    pub fn new(year: i64, month: u32, day: u32) -> Option<Self> {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap => 29,
            2 => 28,
            _ => return None,
        };

        (1..=days)
            .contains(&day)
            .then_some(Self { year, month, day })
    }
    /// The day `days` after 1970-01-01, or before it, by Howard Hinnant's
    /// civil calendar: eras of 400 years, each begun on the 1st of March.
    pub fn of_epoch(days: i64) -> Self {
        let days = days + 719_468;
        let era = days.div_euclid(146_097);
        let of_era = days.rem_euclid(146_097);
        let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
        let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
        let shifted = (5 * of_year + 2) / 153;
        let day = of_year - (153 * shifted + 2) / 5 + 1;
        let month = if shifted < 10 {
            shifted + 3
        } else {
            shifted - 9
        };
        let year = year_of_era + era * 400 + i64::from(month <= 2);

        Self {
            year,
            month: month as u32,
            day: day as u32,
        }
    }
    /// The days from 1970-01-01 to this one: fewer than none, before it.
    pub fn epoch_days(self) -> i64 {
        let year = self.year - i64::from(self.month <= 2);
        let era = year.div_euclid(400);
        let of_era = year.rem_euclid(400);
        let shifted = (i64::from(self.month) + 9) % 12;
        let of_year = (153 * shifted + 2) / 5 + i64::from(self.day) - 1;
        let day_of_era = of_era * 365 + of_era / 4 - of_era / 100 + of_year;

        era * 146_097 + day_of_era - 719_468
    }
    pub const fn year(self) -> i64 {
        self.year
    }
    pub const fn month(self) -> u32 {
        self.month
    }
    pub const fn day(self) -> u32 {
        self.day
    }
}
impl fmt::Display for Day {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

/// A day and the time of it, as [`Wall::civil`] reads an instant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Civil {
    pub day: Day,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

/// When something first and last happened, in milliseconds since a start its
/// holder names: an attempt's output, since the attempt began. The first is
/// never after the last, as made and as read, so what lies between them is
/// a subtraction nobody guards. It is `[first, last]` on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "[u64; 2]", into = "[u64; 2]")]
pub struct Stretch {
    first: u64,
    last: u64,
}
impl Stretch {
    /// It happened once, at `ms`.
    pub const fn at(ms: u64) -> Self {
        Self {
            first: ms,
            last: ms,
        }
    }
    /// It also happened at `ms`: the first of them if that is earlier, the
    /// last if later.
    pub fn through(self, ms: u64) -> Self {
        Self {
            first: self.first.min(ms),
            last: self.last.max(ms),
        }
    }
    /// It happened at `ms`: for the first time where `stretch` is none.
    pub fn mark(stretch: &mut Option<Self>, ms: u64) {
        *stretch = Some(stretch.map_or(Self::at(ms), |stretch| stretch.through(ms)));
    }
    pub const fn first(self) -> u64 {
        self.first
    }
    pub const fn last(self) -> u64 {
        self.last
    }
    /// The milliseconds from the first to the last.
    pub const fn ms(self) -> u64 {
        self.last - self.first
    }
}
impl TryFrom<[u64; 2]> for Stretch {
    type Error = &'static str;

    fn try_from([first, last]: [u64; 2]) -> Result<Self, Self::Error> {
        if first > last {
            return Err("a stretch ends before it begins");
        }
        Ok(Self { first, last })
    }
}
impl From<Stretch> for [u64; 2] {
    fn from(stretch: Stretch) -> Self {
        [stretch.first, stretch.last]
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
    fn a_day_and_its_count_from_1970_say_each_other() {
        let day = |year, month, day| Day::new(year, month, day).unwrap();

        assert_eq!(day(1970, 1, 1).epoch_days(), 0);
        assert_eq!(day(1969, 12, 31).epoch_days(), -1);
        assert_eq!(day(2000, 3, 1).epoch_days(), 11_017);
        assert_eq!(day(2027, 1, 1).epoch_days(), 20_819);
        assert_eq!(Day::of_epoch(20_819).to_string(), "2027-01-01");
        assert_eq!(Day::of_epoch(-1).to_string(), "1969-12-31");

        // Every day of eight centuries, both ways, each a day after the last.
        let mut last = Day::of_epoch(-146_098);
        for days in -146_097..146_097 * 2 {
            let day = Day::of_epoch(days);

            assert_eq!(day.epoch_days(), days, "{day}");
            assert_eq!(Day::new(day.year(), day.month(), day.day()), Some(day));
            assert!(day > last, "{day} after {last}");
            last = day;
        }
    }

    #[test]
    fn a_day_no_calendar_has_is_not_made() {
        for (year, month, day) in [
            (2026, 2, 29),
            (2026, 2, 31),
            (2100, 2, 29),
            (2026, 4, 31),
            (2026, 0, 1),
            (2026, 13, 1),
            (2026, 1, 0),
            (2026, 1, 32),
        ] {
            assert_eq!(Day::new(year, month, day), None, "{year}-{month}-{day}");
        }
        for (year, month, day) in [(2024, 2, 29), (2000, 2, 29), (2026, 12, 31)] {
            assert!(Day::new(year, month, day).is_some(), "{year}-{month}-{day}");
        }
    }

    #[test]
    fn an_instant_reads_as_the_day_and_time_a_wall_at_an_offset_shows() {
        // 2027-01-01T00:00:00Z.
        let wall = Wall::from_millis(1_798_761_600_000);

        let utc = wall.civil(0);
        assert_eq!(utc.day.to_string(), "2027-01-01");
        assert_eq!((utc.hour, utc.minute, utc.second), (0, 0, 0));

        // West of UTC it is still the evening before, and the year before.
        let west = wall.after(61_999).civil(-5 * 3600);
        assert_eq!(west.day.to_string(), "2026-12-31");
        assert_eq!((west.hour, west.minute, west.second), (19, 1, 1));

        // An offset reaches back before 1970 and nothing wraps.
        let before = Wall::from_millis(0).civil(-1);
        assert_eq!(before.day.to_string(), "1969-12-31");
        assert_eq!((before.hour, before.minute, before.second), (23, 59, 59));
        assert_eq!(Wall::from_millis(u64::MAX).civil(i32::MAX).second, 58);
    }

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

        // A wall instant moves and spans without leaving its range.
        let wall = Wall::from_millis(1_000);
        assert_eq!(wall.after(500), Wall::from_millis(1_500));
        assert_eq!(wall.before(400), Wall::from_millis(600));
        assert_eq!(wall.before(2_000), Wall::from_millis(0));
        assert_eq!(Wall::from_millis(u64::MAX).after(1).millis(), u64::MAX);
        assert_eq!(wall.after(500).since(wall), 500);
        assert_eq!(wall.since(wall.after(500)), 0, "a clock set back");
    }

    #[test]
    fn a_stretch_never_ends_before_it_begins() {
        let mut stretch = None;
        Stretch::mark(&mut stretch, 300);
        assert_eq!(stretch, Some(Stretch::at(300)));
        Stretch::mark(&mut stretch, 900);
        // A clock read out of order widens it, and never turns it round.
        Stretch::mark(&mut stretch, 200);
        let stretch = stretch.unwrap();
        assert_eq!(
            (stretch.first(), stretch.last(), stretch.ms()),
            (200, 900, 700)
        );

        // It is its two numbers on the wire, and one that ends before it
        // begins is not read.
        assert_eq!(serde_json::to_string(&stretch).unwrap(), "[200,900]");
        assert_eq!(
            serde_json::from_str::<Stretch>("[200,900]").unwrap(),
            stretch
        );
        assert_eq!(
            serde_json::from_str::<Stretch>("[7,7]").unwrap(),
            Stretch::at(7)
        );
        let reversed = serde_json::from_str::<Stretch>("[900,200]").unwrap_err();
        assert!(reversed.to_string().contains("ends before it begins"));
        assert!(serde_json::from_str::<Stretch>("[1]").is_err());
        assert!(serde_json::from_str::<Stretch>("[1,2,3]").is_err());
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
