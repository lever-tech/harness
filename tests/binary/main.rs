//! The tests that run the built binary, as one test crate: one build and one
//! link for all of them. `spawn.rs` keeps its own binary, as it says why.
#[path = "../support/mod.rs"]
mod support;

mod agent;
mod faults;
mod local;
mod phone;
mod setup;
mod tui;
