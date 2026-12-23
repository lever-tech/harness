//! The way to the owner of the sessions: a child's pipes on a desktop, and
//! the server's stream in a browser. Both carry whole lines and read none.
use std::sync::Arc;

use rune::FileHandle;

#[cfg(target_arch = "wasm32")]
mod browser;
#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(any(target_arch = "wasm32", test))]
mod sse;

#[cfg(target_arch = "wasm32")]
pub use browser::{Launch, Link};
#[cfg(not(target_arch = "wasm32"))]
pub use native::{Launch, Link};

/// Lines the owner said that the window has not read: its reader waits past it.
const DOWN_MOST: usize = 256;

/// Lines the window said that have not gone.
const UP_MOST: usize = 256;

/// Wakes the window: something is there to be read.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// What came down.
#[derive(Debug, PartialEq, Eq)]
pub enum Down {
    Line(Vec<u8>),
    /// A file did not go, and why. That one did is the owner's to say.
    #[cfg_attr(
        not(target_arch = "wasm32"),
        expect(dead_code, reason = "a pipe answers at once")
    )]
    Unsent {
        tag: u64,
        why: String,
    },
    /// The link is gone, and why where that is known.
    Gone(String),
}

/// A file on its way to a session, under the number it was given.
pub struct Upload {
    pub tag: u64,
    pub session: String,
    pub file: FileHandle,
}
