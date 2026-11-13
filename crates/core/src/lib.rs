//! lh's portable values, formats and rules: records, messages, errors with
//! their class, usage and cost, time as a value, URLs, strict JSON, base64,
//! argv, key and colour values, provider observations,
//! the provider wires (request bodies, stream decoding, the prefix hash
//! over a host-supplied digest), SSE framing, the log fold `History`, policy
//! rules and decisions, and persisted warming phases. No host I/O, no clock, no
//! paths: every crate above it builds on these.
#![deny(unreachable_pub, clippy::pub_use)]
pub mod argv;
pub mod base64;
pub mod color;
pub mod compaction;
pub mod conversation;
pub mod digest;
pub mod error;
pub mod event;
pub mod grant;
pub mod history;
pub mod input;
pub mod json;
pub mod keys;
pub mod live;
pub mod media;
pub mod policy;
pub mod projection;
pub mod record;
pub mod sse;
pub mod status;
pub mod text;
pub mod time;
pub mod tool;
pub mod trace;
pub mod url;
pub mod usage;
pub mod value;
pub mod warming;
pub mod wire;

// The names every crate above uses most, at the root.
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use error::{Error, Fact, Result};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use media::{KINDS, Kind, Media, Urls};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use time::{Moment, Wall};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use url::Url;
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use wire::{CacheTtl, Effort, Reasoning, Recorded, Wire};

/// The guard of `mutex`. A panic while another holder had it leaves the data
/// as that holder left it, which every lock here accepts.
pub fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub mod diagnostic;
