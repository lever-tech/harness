//! lh's portable values, formats and rules: records, messages, errors, usage
//! and cost, time as a value, URLs, strict JSON, base64, argv, the authority
//! protocol, key, alias and colour values, the live-file name, provider wire
//! values, policy decisions and warming economics. No host I/O, no clock, no
//! paths: every crate above it builds on these.
#![deny(unreachable_pub, clippy::pub_use)]
pub mod argv;
pub mod authority;
pub mod base64;
pub mod color;
pub mod command;
pub mod conversation;
pub mod error;
pub mod event;
pub mod json;
pub mod keys;
pub mod live;
pub mod media;
pub mod meta;
pub mod policy;
pub mod record;
pub mod text;
pub mod time;
pub mod trace;
pub mod url;
pub mod usage;
pub mod warming;
pub mod wire;

// The names every crate above uses most, at the root.
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use authority::Notice;
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use error::{Error, Fact, Result};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use event::{AuthorityEvent, Event, Snapshot, Task};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use live::{Kind as Live, Level};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use media::{KINDS, Kind, Media, Urls};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use meta::Meta;
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use time::{Moment, Wall};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use url::Url;
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use wire::{CacheTtl, Done, Effort, Failed, Reasoning, Recorded, Wire};
