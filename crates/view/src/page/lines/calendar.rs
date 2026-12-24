//! Calendar labels from recorded wall instants and a supplied offset.
use lh_core::time::Wall;

/// Show a local hour and minute, wrapping negative offsets across midnight.
pub(super) fn time(at: Wall, offset_seconds: i32) -> String {
    let civil = at.civil(offset_seconds);

    format!("{:02}:{:02}", civil.hour, civil.minute)
}

/// Show a local hour, minute and second: two of the same minute tell apart.
pub fn second(at: Wall, offset_seconds: i32) -> String {
    let civil = at.civil(offset_seconds);

    format!("{:02}:{:02}:{:02}", civil.hour, civil.minute, civil.second)
}

/// Show a local day, hour and minute.
pub(super) fn datetime(at: Wall, offset_seconds: i32) -> String {
    let day = at.civil(offset_seconds).day;
    let time = time(at, offset_seconds);

    format!("{day} {time}")
}

/// Show a coming local hour and minute, with its day where that is not the
/// day of `now`, or where nobody says what day it is.
pub fn near(at: Wall, now: Option<Wall>, offset_seconds: i32) -> String {
    let day = |at: Wall| at.civil(offset_seconds).day;

    match now {
        Some(now) if day(now) == day(at) => time(at, offset_seconds),
        _ => datetime(at, offset_seconds),
    }
}
