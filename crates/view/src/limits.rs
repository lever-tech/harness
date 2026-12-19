//! A plan's rate windows as a border says them: `5h 37% · 7d 12%`, in the
//! palette's voice, and nothing at all where no reading stands or every
//! window it held has reset.
use lh_core::limits::Level;
use lh_core::time::Wall;
use lh_front::line::Style;
use lh_session::client::Mirror;

/// A plan's windows as a border says them, and how loud to say them.
pub struct Plan {
    pub text: String,
    /// The style of the whole: muted, until a window is near its limit.
    pub style: Style,
    /// The palette word of that style, for a surface that names colours:
    /// `muted`, `ask` or `fault`.
    pub word: &'static str,
}

/// The session's plan windows at `wall`: what the provider last said, less
/// every window that has reset since. Nothing where the record declares no
/// limits, no reading has come, or nothing is left to say.
pub fn limits(mirror: &Mirror, wall: Wall) -> Option<Plan> {
    let reading = mirror.runtime.limits.as_ref()?;
    let text = reading.line(wall)?;
    let (style, word) = match reading.level(wall) {
        None => (Style::Muted, "muted"),
        Some(Level::Near) => (Style::Ask, "ask"),
        Some(Level::Over) => (Style::Fault, "fault"),
    };

    Some(Plan { text, style, word })
}

/// How long until the next window of the reading resets, where one is still
/// to: the border redraws then, so a spent window is never shown stale.
pub fn next_reset(mirror: &Mirror, wall: Wall) -> Option<u64> {
    let reading = mirror.runtime.limits.as_ref()?;
    let least = reading
        .open(wall)
        .filter_map(|window| window.reset_ms)
        .map(|reset| reset.since(wall))
        .min();

    least.filter(|left| *left > 0)
}
