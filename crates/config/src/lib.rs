//! lh's settings, parsed from text the host read: the layers a file and its
//! profiles write, merged over the default built in, into one selected
//! profile and the shared settings, split into what the engine and the views
//! take. Strict YAML, the generated manual and its page, and the built-in
//! prompts a field may replace. No host I/O: the caller reads the files,
//! resolves what they include, and names the paths in its errors.
#![deny(unreachable_pub, clippy::pub_use)]
pub mod document;
pub mod layer;
pub mod manual;
pub mod prompts;
pub mod roff;
pub mod settings;
pub mod show;
#[cfg(test)]
mod tests;
pub mod tree;
mod typed;
pub mod yaml;
