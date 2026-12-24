//! What a client and the owner of the sessions agree on, as values.
//!
//! [`protocol`] is what they say to each other and [`record`] is what a log
//! holds. [`mirror::Mirror`] is a session as a client knows it, folded from
//! the records it was sent; [`history`] is what of them a person reads.
//!
//! The engine that runs a session is `lh-session`, which stands on this crate.
//! A client needs none of it, so nothing here may name it.
#![deny(unreachable_pub, clippy::pub_use)]

pub mod approvals;
pub mod dwell;
pub mod edit;
pub mod history;
pub mod input;
pub mod mirror;
pub mod path;
pub mod protocol;
pub mod record;
pub mod roster;
pub mod stats;
pub mod timeline;
