//! The native host's session-lived part, kept by the session's owner between
//! runs and lent to each one: the writer and its history, the engine, the
//! HTTP client of the current settings with the key its command printed, and
//! the owner's warming lane. Nothing here is rebuilt per run unless the
//! settings it came from changed.
use crate::warming::Lane;
use lh_core::{error::Result, warming::Mode};
use lh_engine::{Engine, settings::EngineSettings};
use lh_host::{cancel::Flag, clock::Clock, config::Config, file, http::Client, session::Session};
use std::{
    ffi::OsString,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// The client of one settings revision and the key it carries. The warming
/// driver shares it and reads the key when it sends, so a refresh never
/// holds a copy of an older one.
pub struct Connection {
    pub client: Arc<Client>,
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
    pub fn key(&self) -> Option<String> {
        let key = self.key.lock().unwrap_or_else(|e| e.into_inner());
        key.as_ref().map(|(_, key)| key.clone())
    }
}

/// The native host's state for the session's life: its one writer and the
/// history that writer loaded, the engine, the connection, and the lane.
#[derive(Default)]
pub struct NativeHost {
    /// The session's writer: `None` until a run opens it, and again after
    /// its log faulted, so the next run opens and loads it afresh.
    pub session: Option<Session>,
    engine: Option<Engine>,
    connection: Option<Arc<Connection>>,
    /// The owner's lane, which runs feed while warming is on.
    lane: Option<Arc<Lane>>,
}
impl NativeHost {
    pub fn new(lane: Arc<Lane>) -> Self {
        Self {
            lane: Some(lane),
            ..Self::default()
        }
    }
    /// What a run of `cfg` borrows: the writer's slot, the engine running by
    /// `cfg`, the connection `cfg` asks for, and the lane while `cfg` warms.
    pub(super) fn lend(&mut self, cfg: &Config, path: &Path, clock: &Clock) -> Result<Lent<'_>> {
        let connection = self.connect(cfg, clock)?;
        let lane = self.lane(cfg);
        let settings = EngineSettings::of(cfg);
        let engine = self.engine.get_or_insert_with(|| {
            Engine::open(settings.clone(), file::sha256, path.as_os_str().as_bytes())
        });
        engine.configure(settings);
        Ok(Lent {
            session: &mut self.session,
            engine,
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
pub(super) struct Lent<'a> {
    pub session: &'a mut Option<Session>,
    pub engine: &'a Engine,
    pub connection: Arc<Connection>,
    pub lane: Option<Arc<Lane>>,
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
            let mut cached = self.key.lock().unwrap_or_else(|e| e.into_inner());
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
        *self.key.lock().unwrap_or_else(|e| e.into_inner()) = Some((source, key.clone()));
        Ok(Some(key))
    }
}
