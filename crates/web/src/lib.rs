//! What a graphical client makes of the owner's sessions.
//!
//! A client does what its window or its page is for: keys, editing, focus,
//! scroll, the clipboard. Every line of the owner's reaches
//! [`coordinator::Coordinator`] whole, everything a person does reaches it as
//! an [`action::Action`], and what comes back is the state to draw and the
//! lines still to send. So no client keeps a second reducer of a session, and
//! none reads the wire.
#![deny(unreachable_pub, clippy::pub_use)]

pub mod action;
pub mod blocks;
pub mod coordinator;
pub mod state;

#[cfg(test)]
mod tests;
