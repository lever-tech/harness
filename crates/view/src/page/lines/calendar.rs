//! Gregorian calendar labels from recorded Unix milliseconds and a supplied offset.

/// Local seconds relative to the Unix epoch, without overflow or a host timezone.
fn local(ms: u64, offset_seconds: i32) -> i128 {
    i128::from(ms / 1000) + i128::from(offset_seconds)
}

/// Show a local hour and minute, wrapping negative offsets across midnight.
pub(super) fn time(ms: u64, offset_seconds: i32) -> String {
    let day = local(ms, offset_seconds).rem_euclid(86_400);
    format!("{:02}:{:02}", day / 3600, day % 3600 / 60)
}

/// Convert epoch days through March-based Gregorian eras of exactly 400 years.
pub(super) fn datetime(ms: u64, offset_seconds: i32) -> String {
    let days = local(ms, offset_seconds).div_euclid(86_400) + 719_468;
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
    let time = time(ms, offset_seconds);

    format!("{year:04}-{month:02}-{day:02} {time}")
}
