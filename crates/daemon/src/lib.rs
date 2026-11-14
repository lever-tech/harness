//! The owner of live sessions.
//!
//! A session is a value (`lh-session`); here it meets the world. One
//! [`actor::Actor`] owns a session's machine and its [`log::Log`], drains one
//! mailbox, and performs the machine's effects in order. Nothing else holds
//! the session's state, so nothing is locked: clients, workers, a parent and
//! the children are all senders into the mailbox.
//!
//! The [`registry::Registry`] is the actor that owns the actors: it starts a
//! session when mail comes for it, retires it when nobody needs it, keeps
//! the list every client shows, and answers a parent's `agent` calls.
#![deny(unreachable_pub, clippy::pub_use)]

#[cfg(feature = "server")]
pub mod actor;
#[cfg(feature = "server")]
pub mod connection;
#[cfg(feature = "server")]
pub mod journal;
#[cfg(feature = "server")]
pub mod log;
#[cfg(feature = "server")]
pub mod open;
#[cfg(feature = "server")]
pub mod registry;
#[cfg(feature = "server")]
pub mod socket;
#[cfg(feature = "server")]
pub mod workers;

#[cfg(feature = "server")]
pub mod sessions;

pub mod client;
mod transport;
