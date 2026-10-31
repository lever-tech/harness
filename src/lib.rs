//! Internal modules shared by the CLI and offline qualification tests.
//! This package is not a stable library API. Modules are listed bottom up:
//! each uses only modules listed before it.
#![cfg(unix)]

// ======== Primitives

// Prompts the user sends while a turn runs, taken at its next pause.
pub mod queue;

// ======== Data and transports

// Program rules, run.
pub mod policy;

// Bounded auxiliary prompt-cache refreshes.
pub mod warming;

// ======== Programs

// One turn: model calls and tool calls.
pub mod turn;

// Run-scoped cancellation and approval waiting beneath the session authority.
pub mod control;

pub mod runtime;

// The terminal UI.
pub mod ui;

// The session over HTTP, for a browser on the same network.
pub mod serve;

// The command line.
pub mod cli;

// ======== The portable core's own names

// One log record: a message, a policy decision, a done, and their failure.
pub use lh_core::record;
// What the session authority says over its socket: the run a turn left.
pub use lh_core::authority;
