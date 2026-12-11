//! Closed configuration trees resolved into checked profiles and shared settings.
//! Names, paths and typed reading preserve the writing file's origin. The host
//! supplies text and prompt reading; loading, showing and checking execute nothing.
#![deny(unreachable_pub, clippy::pub_use)]
pub mod billing;
pub mod border;
pub mod check;
pub mod keys;
pub mod layer;
pub mod manual;
pub mod notify;
pub mod path;
pub mod prompts;
mod read;
pub mod roff;
mod schema;
pub mod settings;
pub mod show;
#[cfg(test)]
mod tests;
pub mod theme;
pub mod tree;
mod typed;
pub mod zoom;
