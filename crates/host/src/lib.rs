//! lh's native host: everything that touches the operating system on behalf
//! of the engine and the views. Files, the clock, cancellation and signals,
//! supervised processes, MCP servers, HTTPS, credentials, the session log on
//! disk, the config loader, private Unix sockets and the runtime's client.
//! Modules are listed bottom up: each uses only modules listed before it.
#![cfg(unix)]
#![deny(unreachable_pub, clippy::pub_use)]

/// The program's name, without the glyphs the one-row banner draws before it.
pub const TITLE: &str = "lever harness";
/// The package's version, the same one the user agent carries.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The program and its version, as the line that opens a session, the window
/// title, and `--version` show them: `🭊🭊 lever harness v0.0.0`. The glyphs
/// are part of the name.
pub const NAME: &str = concat!("🭊🭊 lever harness v", env!("CARGO_PKG_VERSION"));

// Error names never carry secrets.
pub mod error;

// The cancel flag and signals.
pub mod cancel;

// Real or test time.
pub mod clock;

// Bounded reads, private files, locked stores, the one SHA-256.
pub mod file;

// Mount entries shared by catalog discovery and user completion.
pub mod mounts;

// A session's values on disk, by digest.
pub mod objects;

// Image types and sizes, read from their structure.
pub mod media;

// Stdout writes that stay cancelable.
pub mod output;

// Private same-user Unix sockets: bind, connect, peer check.
pub mod socket;

// Supervised shell commands.
pub mod executor;

// MCP servers over stdio.
pub mod mcp;

// HTTPS exchanges over pooled connections.
pub mod http;

// One cache refresh, metered and never retried.
pub mod warm;

// The configuration file and its profiles.
pub mod config;

// The conversation log on disk.
pub mod session;

// API key commands and ChatGPT login.
pub mod auth;

// The runtime client: discovery, autostart and the protocol.
pub mod client;

// Shared native view preparation, never a second fold.
pub mod view;

// Bounded native program-rule consultation.
pub mod policy;

pub mod diagnostic;

pub mod inference;

// Process-start descriptor capacity.
pub mod descriptors;
