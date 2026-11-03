//! Resident native resources: a fold-free journal and the session's sole
//! History, the Engine, the current provider connection and the owner's
//! warming lane. Run adapters borrow the fold and journal together on the
//! same session thread.
use crate::warming::Lane;
use lh_core::{error::Result, warming::Mode};
use lh_core::{history::History, lock};
use lh_engine::Engine;
use lh_host::{
    cancel::Flag,
    clock::Clock,
    config::Config,
    http::Client,
    session::{Session, Writer, journal::Journal},
};
use std::{
    ffi::OsString,
    path::PathBuf,
    sync::{Arc, Mutex},
};

/// The client of one settings revision and the key it carries. The warming
/// driver shares it and reads the key when it sends, so a refresh never
/// holds a copy of an older one.
pub(crate) struct Connection {
    pub(crate) client: Arc<Client>,
    /// What the client was built from: a change builds another.
    from: (Option<PathBuf>, bool, Vec<(OsString, OsString)>),
    /// The key and the command, profile and file that printed it: one runs
    /// once per session until the provider refuses its key (TRN08).
    key: Mutex<Option<(Source, String)>>,
}
type Source = (String, String, PathBuf);
impl Connection {
    /// A connection through `client` that already holds `key`.
    #[cfg(test)]
    pub(crate) fn fixed(client: Arc<Client>, key: Option<&str>) -> Arc<Self> {
        let source = || (String::new(), String::new(), PathBuf::new());
        Arc::new(Self {
            client,
            from: (None, false, Vec::new()),
            key: Mutex::new(key.map(|key| (source(), key.to_owned()))),
        })
    }
    pub(crate) fn key(&self) -> Option<String> {
        let key = lock(&self.key);
        key.as_ref().map(|(_, key)| key.clone())
    }
}

/// Bounded ownership metadata for activity probes, never a fold or a writer.
#[derive(Default)]
pub(crate) struct Ownership(Mutex<Option<(u64, u64)>>);
impl Ownership {
    pub(crate) fn present(&self) -> bool {
        lock(&self.0).is_some()
    }
    pub(crate) fn holds(&self, path: &std::path::Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let held = *lock(&self.0);
        held.is_some_and(|identity| {
            std::fs::metadata(path.join(lh_host::session::LOG))
                .is_ok_and(|m| identity == (m.dev(), m.ino()))
        })
    }
    fn set(&self, journal: Option<&Journal>) {
        let identity = journal.and_then(|journal| journal.identity().ok());
        *lock(&self.0) = identity;
    }
}

/// Session-lived resources. The journal holds no fold: a run/idle adapter
/// borrows History with it for checked journal transactions.
#[derive(Default)]
pub(crate) struct NativeHost {
    /// The session's writer: `None` until a run opens it, and again after
    /// its log faulted, so the next run opens and loads it afresh.
    pub(crate) journal: Option<Journal>,
    /// The fold of every record the journal took: one per session, never
    /// replayed per run.
    history: History,
    pub(super) engine: Option<Engine>,
    connection: Option<Arc<Connection>>,
    /// The owner's lane, which runs feed while warming is on.
    lane: Option<Arc<Lane>>,
    ownership: Arc<Ownership>,
}
impl NativeHost {
    pub(crate) fn new(lane: Arc<Lane>, ownership: Arc<Ownership>) -> Self {
        Self {
            lane: Some(lane),
            ownership,
            journal: None,
            history: History::default(),
            engine: None,
            connection: None,
        }
    }
    /// Idle writes borrow the very same fold as active runs.
    pub(crate) fn writer(&mut self, path: &std::path::Path, flag: &Flag) -> Result<Writer<'_>> {
        let (writer, _) = load(&mut self.journal, &mut self.history, path, false, flag)?;
        self.ownership.set(Some(writer.journal));
        Ok(writer)
    }
    /// A never-created reservation has an actual empty fold. A deleted
    /// previously loaded log must not be presented as that empty session.
    pub(crate) fn reserved_history(&self) -> Option<&History> {
        Some(&self.history)
            .filter(|h| h.header().is_none() && h.messages.is_empty() && h.display.is_empty())
    }
    /// End a resource borrow, retaining the journal lock for this owner's life.
    /// Only a failed journal is discarded; the next operation validates a reopen.
    /// Lets the log go; a failed journal is dropped, and answers true.
    pub(crate) fn release(&mut self) -> bool {
        let failed = self.journal.as_ref().is_some_and(|journal| journal.failed);
        if failed {
            self.journal = None;
        }
        self.ownership.set(self.journal.as_ref());
        failed
    }
    /// Close idle native resources on their resident thread before map eviction.
    pub(crate) fn retire(&mut self) {
        self.journal = None;
        self.history = History::default();
        self.engine = None;
        self.connection = None;
        self.ownership.set(None);
    }
    /// What a run of `cfg` borrows: the writer's slot, the engine running by
    /// `cfg`, the connection `cfg` asks for, and the lane while `cfg` warms.
    pub(super) fn lend(&mut self, cfg: &Config, clock: &Clock) -> Result<Lent<'_>> {
        let connection = self.connect(cfg, clock)?;
        let lane = self.lane(cfg);
        Ok(Lent {
            journal: &mut self.journal,
            history: &mut self.history,
            connection,
            lane,
        })
    }
    /// The owner's lane, while `cfg` warms.
    pub(super) fn lane(&self, cfg: &Config) -> Option<Arc<Lane>> {
        (self.lane.clone()).filter(|_| cfg.file.cache_warming != Mode::Off)
    }
    /// The client `cfg` asks for: the one already built unless its CA file,
    /// proxy setting or environment changed (M13F1).
    fn connect(&mut self, cfg: &Config, clock: &Clock) -> Result<Arc<Connection>> {
        let from = (
            cfg.file.ca_file.clone(),
            cfg.file.proxy_env,
            cfg.variables.as_slice().to_vec(),
        );
        if let Some(connection) = self.connection.as_ref().filter(|c| c.from == from) {
            return Ok(connection.clone());
        }
        let client = Client::with_environment(from.0.as_deref(), from.1, &from.2, clock.clone())?;
        let connection = Arc::new(Connection {
            client: Arc::new(client),
            from,
            key: Mutex::new(None),
        });
        self.connection = Some(connection.clone());
        Ok(connection)
    }
}
impl Drop for NativeHost {
    fn drop(&mut self) {
        // Release the actual descriptor before clearing published ownership.
        self.retire();
    }
}
pub(super) struct Lent<'a> {
    pub(crate) journal: &'a mut Option<Journal>,
    pub(crate) history: &'a mut History,
    pub(crate) connection: Arc<Connection>,
    pub(crate) lane: Option<Arc<Lane>>,
}
impl Connection {
    /// The key `cfg`'s profile uses: the one its command printed before,
    /// else the command's output now. `renew` runs the command again.
    pub(super) fn credential(
        &self,
        cfg: &Config,
        renew: bool,
        flag: &Flag,
        clock: &Clock,
    ) -> Result<Option<String>> {
        let Some(command) = cfg.profile.api_key_command.as_deref() else {
            return Ok(None);
        };
        let source = (command.to_owned(), cfg.name.clone(), cfg.path.clone());
        {
            let mut cached = lock(&self.key);
            match cached.take() {
                Some((from, key)) if from == source && !renew => {
                    // This run's commands must not see it either.
                    cfg.variables.remember(&key);
                    *cached = Some((from, key.clone()));
                    return Ok(Some(key));
                }
                _ => {}
            }
        }
        let key = super::api_key(cfg, command, flag, clock)?;
        *lock(&self.key) = Some((source, key.clone()));
        Ok(Some(key))
    }
}

/// Load only at first open, explicit reopen, or a changed external writer.
/// The streamed fold moves straight into the engine; Journal keeps no fold.
pub(super) fn load<'a>(
    slot: &'a mut Option<Journal>,
    history: &'a mut lh_core::history::History,
    path: &std::path::Path,
    create: bool,
    flag: &Flag,
) -> Result<(Writer<'a>, bool)> {
    let acquired = match slot.as_mut() {
        Some(journal) => Writer {
            journal,
            history: &mut *history,
        }
        .acquire(flag)?,
        None => false,
    };
    if acquired {
        return Ok((
            Writer {
                journal: slot.as_mut().expect("acquired writer"),
                history,
            },
            false,
        ));
    }
    *slot = None;
    let (mut session, created) = if create {
        Session::open(path)?
    } else {
        (Session::existing(path)?, false)
    };
    if !created {
        session.load(flag)?;
    } else if history.header().is_none() {
        // A log begun from nothing extends the empty fold a view may have
        // read; only a replaced lifetime takes the new identity.
        session.history.epoch = history.epoch;
    }
    *history = session.history;
    *slot = Some(session.journal);
    Ok((
        Writer {
            journal: slot.as_mut().expect("loaded writer"),
            history,
        },
        created,
    ))
}
