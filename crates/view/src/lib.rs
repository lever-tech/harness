//! What a person sees of a session and does to it, as values.
//!
//! Nothing here draws or reads a key. A surface (the terminal, a page) hands
//! in what happened and paints what comes out, so the two cannot differ in
//! what a click, a key or a fold means.
//!
//! [`outline::Outline`] is the one widget that shows a tree: the history.
//! [`page`] says what of a session goes into it. [`menu::Menu`] is the one
//! list to choose from. [`command::COMMANDS`] is everything a person can
//! do, and [`keys::Keymap`] is how keys reach it.
#![deny(unreachable_pub, clippy::pub_use)]

pub mod app;
pub mod command;
pub mod composer;
pub mod composer_paint;
pub mod dwell;
pub mod keys;
pub mod menu;
pub mod outline;
pub mod page;
pub mod paint;
pub mod roster;

// A paint-only clock; it never changes the owner's phase or history.
mod spinner {
    pub(crate) const FRAME_MS: u64 = 125;
    const FRAMES: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];

    pub(crate) fn frame(now_ms: u64) -> &'static str {
        FRAMES[(now_ms / FRAME_MS % FRAMES.len() as u64) as usize]
    }

    pub(crate) fn due(now_ms: u64) -> Option<u64> {
        now_ms.checked_add(FRAME_MS - now_ms % FRAME_MS)
    }
}
