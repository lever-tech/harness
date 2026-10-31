//! Internal modules shared by the CLI and offline qualification tests.
//! This package is not a stable library API. Modules are listed bottom up:
//! each uses only modules listed before it.
#![cfg(unix)]

/// The program's name, without the glyphs the one-row banner draws before it.
pub const TITLE: &str = "lever harness";
/// The package's version, the same one the user agent carries.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The program and its version, as the line that opens a session, the window
/// title, and `--version` show them: `🭊🭊 lever harness v0.0.0`. The glyphs
/// are part of the name; the version is the package's, the same one the user
/// agent carries.
pub const NAME: &str = concat!("🭊🭊 lever harness v", env!("CARGO_PKG_VERSION"));

// ======== Primitives

// Text checks and escaping.
pub mod text;

// The manual as a page, for `man`.
pub mod roff;

// Error names, never secrets.
pub mod error;

// The cancel flag and signals.
pub mod cancel;

// Real or test time.
pub mod clock;

// Prompts the user sends while a turn runs, taken at its next pause.
pub mod queue;

// URL-safe base64.
pub mod base64;

// Strict JSON parsing and bounded encoding.
pub mod json;

// Strict YAML for the files a user writes: the configuration and a policy.
pub mod yaml;

// Bounded reads, private files, locked stores.
pub mod file;

// Image types and sizes, read from their structure.
pub mod media;

// Keys and what they do: parsed from config, decoded from the terminal.
pub mod keys;

// Stdout writes that stay cancelable.
pub mod output;

// ======== Data and transports

// Messages, calls, results, and their order.
pub mod conversation;

// Token counts and cost estimates.
pub mod usage;

// Event stream framing.
pub mod sse;

// Supervised shell commands.
pub mod executor;

// MCP servers over stdio.
pub mod mcp;

// One HTTPS exchange.
pub mod http;

// Provider protocols: requests out, replies in.
pub mod wire;

// Command rules.
pub mod policy;

// The configuration file and its profiles.
pub mod config;

// The conversation log on disk.
pub mod session;

// API key commands and ChatGPT login.
pub mod auth;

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

#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod test_support;
// The support module names this crate `lh`, as the tests outside it do.
#[cfg(test)]
extern crate self as lh;
