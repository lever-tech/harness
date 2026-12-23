//! Portable values and rules for sessions and models.
//! Records, conversations, policy, usage and model vocabulary live here.
//! No provider codecs, host I/O or clocks.
#![deny(unreachable_pub, clippy::pub_use)]
pub mod argv;
pub mod base64;
pub mod chat;
pub mod compaction;
pub mod conversation;
pub mod digest;
pub mod error;
pub mod grant;
pub mod json;
pub mod limits;
pub mod media;
pub mod model;
pub mod path;
pub mod percent;
pub mod policy;
pub mod record;
pub mod status;
pub mod text;
pub mod time;
pub mod tool;
pub mod url;
pub mod usage;
pub mod value;

// The names every crate above uses most, at the root.
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use error::{Error, Fact, Result};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use media::{KINDS, Kind, Media, Urls};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use model::{CacheTtl, Effort, Wire};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use time::{Moment, Wall};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use url::Url;

/// The guard of `mutex`. A panic while another holder had it leaves the data
/// as that holder left it, which every lock here accepts.
pub fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub mod diagnostic;
