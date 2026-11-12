//! The owner of live sessions.
//!
//! A session is a value (`lh-session`); here it meets the world. One
//! [`actor::Actor`] owns a session's machine and its [`log::Log`], drains one
//! mailbox, and performs the machine's effects in order. Nothing else holds
//! the session's state, so nothing is locked: clients, workers, a parent and
//! the children are all senders into the mailbox.
#![deny(unreachable_pub, clippy::pub_use)]

pub mod actor;
pub mod log;
