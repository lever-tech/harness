include!("tui/part1.rs");
include!("tui/part2.rs");

#[path = "shared.rs"]
pub(super) mod shared;

#[path = "scripted.rs"]
mod scripted;

// Live control is another real CLI view; reuse the gated provider and PTY.
