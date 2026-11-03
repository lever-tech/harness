//! The portable session engine: model streams, retry and credential renewal,
//! whole-batch policy and tools, compaction, input and durable-Done follow-ups.
//! Every effect goes through [`host::Host`]: the native resource adapter or
//! `SyntheticHost` (feature `testing`) for the in-process scenario runner.
//! No file, socket, process, thread, lock, environment or clock access.
#![deny(unreachable_pub, clippy::pub_use)]

pub mod admission;
mod children;
mod compaction;
pub mod frame;
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use children::{ChildActivity, ChildWait, child_repairs, resolve_agent};
pub mod host;
pub mod input;
pub mod model;
mod serve;
pub mod settings;
pub mod stream;
#[cfg(feature = "testing")]
pub mod synthetic;
pub mod tools;
pub mod warming;

use lh_core::digest::Digest;
use settings::EngineSettings;

/// What one session's runs share, for the session's life: the settings they
/// run by, the digest the host supplies, and the
/// session's prompt-cache key. The session's History is the host's: the
/// engine reads and appends it only through [`host::Host`].
pub struct Engine {
    settings: EngineSettings,
    digest: Digest,
    cache_key: String,
}
impl Engine {
    /// The engine for the session the host names by `session`'s bytes.
    pub fn open(settings: EngineSettings, digest: Digest, session: &[u8]) -> Self {
        Self {
            cache_key: model::cache_key(digest, session),
            settings,
            digest,
        }
    }
    /// The settings the next run goes by: the session's engine outlives
    /// a settings change, its prompt-cache key does not change with them.
    pub fn configure(&mut self, settings: EngineSettings) {
        self.settings = settings;
    }
    pub fn settings(&self) -> &EngineSettings {
        &self.settings
    }
    /// The per-session ID prompt caches and backends route by: stable across
    /// runs and restarts, and it does not reveal what names the session.
    pub fn cache_key(&self) -> &str {
        &self.cache_key
    }
}

/// One run's state, from `Started` to `Done`. A new run starts from
/// `Run::default()`, so nothing here outlives its run (RV02).
#[derive(Debug, Default)]
pub struct Run {
    inputs: input::Input,
    /// The first routing token a response head gave in this run. Never
    /// journaled or inherited; cleared on any successful renewal.
    affinity: Option<String>,
    /// The last model call failed by its request: the network, the provider,
    /// or what the provider sent; not lh, its log, or a cancel.
    request_failed: bool,
    /// A compaction failed on its own in this run: no automatic one again.
    compaction_failed: bool,
    /// The user stopped the run while its children ran: it waits for them,
    /// and only a close or a force ends its boundaries now.
    stopped: bool,
}
impl Run {
    fn boundary(
        &mut self,
        host: &mut dyn host::Host,
        at: host::Boundary,
    ) -> lh_core::error::Result<()> {
        loop {
            admission::service(host);
            let inbox = host.next(at);
            self.inputs.accept(inbox.inputs)?;
            let stop = match inbox.intent {
                input::Intent::Run => false,
                input::Intent::Stop => !self.stopped,
                input::Intent::Force => true,
            };
            if stop || inbox.close {
                return Err(lh_core::error::Error::new(lh_core::error::Error::CANCELLED));
            }
            if !matches!(at, host::Boundary::Until(until) if host.now() < until) {
                return Ok(());
            }
        }
    }

    pub fn affinity(&self) -> Option<&str> {
        self.affinity.as_deref()
    }
}

#[cfg(test)]
mod tests;
