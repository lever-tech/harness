//! A session as a value.
//!
//! The log is the only truth: [`fold::State`] is what its records mean, and
//! nothing a session knows lives anywhere else. [`machine::Machine`] is the
//! session's behaviour: it takes everything that can happen as an input with
//! the time it happened, and answers with the effects it wants. It never
//! blocks, reads no clock, and touches no file, socket, process or lock, so a
//! test drives it with values and a crash is recovered by folding the log
//! again.
//!
//! Whoever owns a session (the daemon's actor, a test) performs the effects
//! in order and feeds their results back as inputs.
#![deny(unreachable_pub, clippy::pub_use)]

mod input;

pub mod approvals;
pub mod client;
pub mod dwell;
pub mod edit;
pub mod fold;
pub mod history;
pub mod machine;
pub mod protocol;
pub mod record;
pub mod retry;
pub mod roster;
pub mod stats;
