//! Portable styled lines, Markdown parsing and display-column measurement.
#![deny(unreachable_pub, clippy::pub_use)]
pub mod border;
pub mod keys;
pub mod line;
pub mod markdown;
pub mod notify;
pub mod source;
pub mod spell;
pub mod theme;
pub mod width;
pub mod zoom;

#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use line::Line;
