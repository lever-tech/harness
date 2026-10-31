//! Terminal lines: the portable core's types and layout, plus the one native
//! fact the core cannot read: a session's local date.
pub use lh_front::line::*;

/// The day a session began, `2026-10-04`, in the local time zone, the one
/// the user reads dates in; `?` for a session from before its record existed,
/// or a time too far out to hold a date.
pub fn date(ms: u64) -> String {
    let zero = || "?".into();
    let Some(seconds) = i64::try_from(ms / 1000).ok().filter(|s| *s >= 0) else {
        return zero();
    };
    // SAFETY: `localtime_r` writes the broken-down time it is given, and
    // reads no shared state; the value is copied out before it can change.
    let local = unsafe {
        let time = libc::time_t::from(seconds);
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&raw const time, &mut tm).is_null() {
            return zero();
        }
        (tm.tm_year, tm.tm_mon, tm.tm_mday)
    };
    let (year, month, day) = (i64::from(local.0) + 1900, local.1 + 1, local.2);
    match year {
        -9999..=9999 => format!("{year:04}-{month:02}-{day:02}"),
        _ => zero(),
    }
}
