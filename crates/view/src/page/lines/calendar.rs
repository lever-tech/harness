//! Gregorian calendar labels from recorded wall instants and a supplied offset.
use lh_core::time::Wall;

/// Local seconds relative to the Unix epoch, without overflow or a host timezone.
fn local(at: Wall, offset_seconds: i32) -> i128 {
    i128::from(at.millis() / 1000) + i128::from(offset_seconds)
}

/// The hour, minute and second of a local day, wrapping negative offsets
/// across midnight.
fn clock(at: Wall, offset_seconds: i32) -> (i128, i128, i128) {
    let day = local(at, offset_seconds).rem_euclid(86_400);

    (day / 3600, day % 3600 / 60, day % 60)
}

/// Show a local hour and minute, wrapping negative offsets across midnight.
pub(super) fn time(at: Wall, offset_seconds: i32) -> String {
    let (hour, minute, _) = clock(at, offset_seconds);

    format!("{hour:02}:{minute:02}")
}

/// Show a local hour, minute and second: two of the same minute tell apart.
pub(crate) fn second(at: Wall, offset_seconds: i32) -> String {
    let (hour, minute, second) = clock(at, offset_seconds);

    format!("{hour:02}:{minute:02}:{second:02}")
}

/// Convert epoch days through March-based Gregorian eras of exactly 400 years.
pub(super) fn datetime(at: Wall, offset_seconds: i32) -> String {
    let days = local(at, offset_seconds).div_euclid(86_400) + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month + 2) / 5 + 1;
    let month = month + if month < 10 { 3 } else { -9 };
    let year = year + i128::from(month <= 2);
    let time = time(at, offset_seconds);

    format!("{year:04}-{month:02}-{day:02} {time}")
}
