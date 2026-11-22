//! What a browser page makes of the owner's sessions.
//!
//! A page does what a browser is for — keys, native editing and IME, focus,
//! scroll, the DOM, the clipboard — and nothing else. Every line of the
//! owner's reaches [`coordinator::Coordinator`] as text, and what comes back
//! is the state a page renders and the lines it still has to send. So there
//! is no second copy of the session reducer in JavaScript, and no wire JSON
//! is parsed there.
//!
//! The module here is only how bytes get in and out of that coordinator
//! ([`abi`]). A page writes into a buffer this module owns, of exactly the
//! length it asked for, and reads back the address of a four-byte
//! little-endian length and the UTF-8 JSON after it. A page never hands a
//! pointer back: the room is the module's, so nothing a page says about
//! memory can be taken for one.
//!
//! What arrives is framed by one byte:
//!
//! - `!` and one JSON UI action, `{"type":"connect",…}` on;
//! - `+` and one raw line of the owner's, as it came down the stream.
//!
//! An action is never carried inside a line of the owner's, nor the other
//! way around.
#![deny(unreachable_pub, clippy::pub_use)]

pub mod abi;
pub mod action;
pub mod blocks;
pub mod coordinator;
mod markdown;
#[cfg(test)]
mod parity;
pub mod state;

#[cfg(test)]
mod tests;
