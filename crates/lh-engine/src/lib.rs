//! The session engine: the policy of a run's model calls — the request body,
//! attempts, retry, credential renewal, what a broken stream keeps — and
//! compaction with its prompts. Every effect goes through a [`host::Host`]:
//! the runtime's native host, or `SyntheticHost` (feature `testing`) for the
//! in-process scenario runner. Portable: no file, socket, process, thread,
//! lock, environment or clock.
#![deny(unreachable_pub, clippy::pub_use)]

mod compaction;
pub mod host;
pub mod model;
pub mod settings;
#[cfg(feature = "testing")]
pub mod synthetic;
pub mod warming;

use lh_core::digest::Digest;
use settings::EngineSettings;

/// What one session's runs share, for the session's life: the settings they
/// run by, the digest the host supplies, and the session's prompt-cache key.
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
    /// The first routing token a response head gave in this run. Never
    /// journaled or inherited; cleared on any successful renewal.
    affinity: Option<String>,
    /// The last model call failed by its request: the network, the provider,
    /// or what the provider sent; not lh, its log, or a cancel.
    request_failed: bool,
    /// A compaction failed on its own in this run: no automatic one again.
    compaction_failed: bool,
}
impl Run {
    pub fn affinity(&self) -> Option<&str> {
        self.affinity.as_deref()
    }
}

#[cfg(test)]
mod tests;
