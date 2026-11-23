//! One private atomic token record per server, with cross-process serialization.
use super::{Until, credentials::check};
use crate::{
    clock::Clock,
    file::{self, Directory, Locked, Open},
};
use lh_config::layer::RemoteMcp;
use lh_core::{
    base64,
    error::{Error, Result},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    path::{Path, PathBuf},
};

pub(super) const LIMIT: usize = 32 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub binding: String,
    pub generation: String,
    pub token: Option<Token>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Token {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at_ms: u64,
    pub refresh_at_ms: u64,
    pub scopes: Vec<String>,
    pub client_id: String,
    #[serde(default)]
    pub token_endpoint: Option<String>,
    #[serde(default)]
    pub login_id: Option<String>,
}
impl Token {
    pub(super) fn validate(&self) -> Result<()> {
        super::credentials::access_token(&self.access_token)?;
        if let Some(token) = &self.refresh_token {
            crate::auth::token(token)?;
        }
        if let Some(endpoint) = &self.token_endpoint
            && lh_config::layer::mcp_oauth_url(endpoint).is_err()
        {
            return Err(Error::new("InvalidCredential"));
        }
        if let Some(login_id) = &self.login_id
            && (login_id.is_empty()
                || login_id.len() > 128
                || !login_id.bytes().all(|b| (33..127).contains(&b)))
        {
            return Err(Error::new("InvalidCredential"));
        }
        if self.client_id.is_empty()
            || self.client_id.len() > 4096
            || !self.client_id.bytes().all(|b| (33..127).contains(&b))
            || self.scopes.len() > 32
            || self.scopes.iter().any(|s| !lh_config::layer::mcp_scope(s))
            || self.refresh_at_ms == 0
            || self.refresh_at_ms > self.expires_at_ms
        {
            return Err(Error::new("InvalidCredential"));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct Store {
    root: PathBuf,
    name: String,
    pub binding: String,
    #[cfg(test)]
    pub fail_save: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
pub(super) struct Held {
    dir: Directory,
    _lock: Locked,
    name: String,
    binding: String,
    #[cfg(test)]
    fail_save: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Store {
    pub(super) fn new(state: &Path, name: &str, remote: &RemoteMcp) -> Result<Self> {
        if !lh_core::conversation::server_named(name) {
            return Err(Error::new("InvalidServerName"));
        }
        let mut scopes = remote
            .oauth
            .as_ref()
            .map_or_else(Vec::new, |o| o.scopes.clone());
        scopes.sort();
        scopes.dedup();
        let oauth = remote.oauth.as_ref().map(|o| (&o.issuer, &o.client_id));
        let bytes = serde_json::to_vec(&(&remote.url, &remote.headers, oauth, scopes))
            .map_err(|_| Error::new("InvalidCredentialBinding"))?;
        Ok(Self {
            root: state.join("mcp/credentials"),
            name: format!("{name}.json"),
            binding: base64::encode(&file::sha256(&bytes)),
            #[cfg(test)]
            fail_save: Default::default(),
        })
    }

    fn prepare(&self) -> Result<(Directory, File)> {
        file::create_dir(&self.root)?;
        let dir = Directory::open(&self.root)?;
        let lock = dir.file(&format!("{}.lock", self.name), Open::Either)?;
        Ok((dir, lock))
    }

    fn held(&self, dir: Directory, lock: Locked) -> Held {
        Held {
            dir,
            _lock: lock,
            name: self.name.clone(),
            binding: self.binding.clone(),
            #[cfg(test)]
            fail_save: self.fail_save.clone(),
        }
    }

    pub(super) fn lock(&self, clock: &Clock, until: Until<'_>) -> Result<Held> {
        check(clock, until)?;
        let (dir, mut file) = self.prepare()?;
        let lock = loop {
            match Locked::take(file)? {
                Ok(lock) => break lock,
                Err(held) => file = held,
            }

            check(clock, until)?;
            clock.sleep(until.1, std::time::Duration::from_millis(5))?;
        };

        check(clock, until)?;
        Ok(self.held(dir, lock))
    }

    /// A refusal never waits behind a refresh or overwrites a newer generation.
    pub(super) fn refuse(&self, generation: &str) -> Result<()> {
        let (dir, file) = self.prepare()?;
        let Ok(lock) = Locked::take(file)? else {
            return Ok(());
        };
        let held = self.held(dir, lock);
        let record = held.read()?;
        if record.as_ref().is_some_and(|r| r.generation == generation) {
            held.put(None, Some(generation))?;
        }
        Ok(())
    }
}
impl Held {
    pub(super) fn read(&self) -> Result<Option<Record>> {
        let Some(file) = file::missing(self.dir.file(&self.name, Open::Read))? else {
            return Ok(None);
        };
        let bytes = file::read_all(file, LIMIT)?;
        let record: Record =
            serde_json::from_slice(&bytes).map_err(|_| Error::new("InvalidCredentialStore"))?;
        if record.binding != self.binding {
            return Err(Error::new("LoginRequired"));
        }
        if record.generation.is_empty() || record.generation.len() > 128 {
            return Err(Error::new("InvalidCredentialStore"));
        }
        if let Some(token) = &record.token {
            token.validate()?;
        }
        Ok(Some(record))
    }

    pub(super) fn put(&self, token: Option<Token>, expected: Option<&str>) -> Result<String> {
        if self.read()?.as_ref().map(|r| r.generation.as_str()) != expected {
            return Err(Error::new("CredentialSuperseded"));
        }
        if let Some(token) = &token {
            token.validate()?;
        }
        #[cfg(test)]
        if token.is_some() && self.fail_save.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Error::new("InjectedSaveFailure"));
        }
        let generation = file::random()?;
        let record = Record {
            binding: self.binding.clone(),
            generation: generation.clone(),
            token,
        };
        let bytes = serde_json::to_vec(&record).map_err(|_| Error::new("InvalidCredential"))?;
        if bytes.len() > LIMIT {
            return Err(Error::new("CredentialLimit"));
        }
        file::replace(&self.dir, &self.name, &bytes)?;
        Ok(generation)
    }

    /// Explicit login/logout may replace a record bound to previous configuration.
    pub(super) fn clear(&self) -> Result<String> {
        let generation = file::random()?;
        let record = Record {
            binding: self.binding.clone(),
            generation: generation.clone(),
            token: None,
        };
        file::replace(
            &self.dir,
            &self.name,
            &serde_json::to_vec(&record).map_err(|_| Error::new("InvalidCredential"))?,
        )?;
        Ok(generation)
    }
}
