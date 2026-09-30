//! Internal modules shared by the CLI and offline qualification tests.
//! This package is not a stable library API.
#![cfg(unix)]

pub mod app;
pub mod auth;
pub mod cancel;
pub mod chat;
pub mod cli;
pub mod config;
pub mod conversation;
pub mod credentials;
pub mod error;
pub mod executor;
pub mod http;
pub mod inference;
pub mod json;
pub mod login;
pub mod models;
pub mod output;
pub mod policy;
pub mod private;
pub mod responses;
pub mod session;
pub mod setup;
pub mod tui;
pub mod tui_config;

pub mod sse;
#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod test_support;
