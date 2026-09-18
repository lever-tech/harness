use crate::{
    error::{Error, Result},
    json,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::OpenOptions,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Component, Path, PathBuf},
};

pub const CODEX_ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Wire {
    #[default]
    ChatCompletions,
    OpenaiResponses,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub version: u32,
    pub endpoint: String,
    pub model: String,
    #[serde(default)]
    pub wire: Wire,
    pub api_key_env: Option<String>,
    pub auth_dir: Option<PathBuf>,
    pub instructions: Option<PathBuf>,
    pub policy: Option<PathBuf>,
    #[serde(default = "default_cwd")]
    pub cwd: PathBuf,
    pub shell: Option<PathBuf>,
    pub ca_file: Option<PathBuf>,
    #[serde(default)]
    pub allow_http: bool,
    #[serde(default)]
    pub allow_http_credentials: bool,
    #[serde(default)]
    pub proxy_env: bool,
    #[serde(default = "steps")]
    pub max_steps: u32,
    pub max_tokens: Option<u32>,
    #[serde(default = "context")]
    pub context_bytes: usize,
    #[serde(default = "request_timeout")]
    pub request_timeout_ms: u32,
    #[serde(default = "command_timeout")]
    pub command_timeout_ms: u32,
}
fn default_cwd() -> PathBuf {
    PathBuf::from(".")
}
fn steps() -> u32 {
    16
}
fn context() -> usize {
    2 * 1024 * 1024
}
fn request_timeout() -> u32 {
    120_000
}
fn command_timeout() -> u32 {
    60_000
}

impl Config {
    pub fn load(path: &Path, model: Option<&str>) -> Result<Self> {
        let path = resolve(&std::env::current_dir()?, path)?;
        let mut config: Self = json::parse(&read(&path, 1024 * 1024)?)?;
        if let Some(model) = model {
            config.model = model.into();
        }
        config.validate()?;
        let base = path.parent().ok_or(Error::new("InvalidPath"))?;
        config.cwd = resolve(base, &config.cwd)?;
        for path in [
            &mut config.auth_dir,
            &mut config.instructions,
            &mut config.policy,
            &mut config.shell,
            &mut config.ca_file,
        ]
        .into_iter()
        .flatten()
        {
            *path = resolve(base, path)?;
        }
        if !config.cwd.is_dir() {
            return Err(Error::new("InvalidDirectory"));
        }
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != 1 {
            return Err(Error::new("UnsupportedVersion"));
        }
        if !valid_text(&self.model, 256)
            || self.endpoint.len() > 4096
            || self.cwd.as_os_str().is_empty()
            || !(1..=128).contains(&self.max_steps)
            || !(1024..=4 * 1024 * 1024).contains(&self.context_bytes)
            || !(1..=600_000).contains(&self.request_timeout_ms)
            || !(1..=300_000).contains(&self.command_timeout_ms)
            || self.max_tokens.is_some_and(|n| !(1..=65536).contains(&n))
        {
            return Err(Error::new("InvalidConfig"));
        }
        let url = url::Url::parse(&self.endpoint).map_err(|_| Error::new("InvalidEndpoint"))?;
        if url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(Error::new("InvalidEndpoint"));
        }
        if self.auth_dir.is_some()
            && (self.wire != Wire::OpenaiResponses
                || self.endpoint != CODEX_ENDPOINT
                || self.api_key_env.is_some()
                || self.allow_http
                || self.allow_http_credentials
                || self.max_tokens.is_some())
        {
            return Err(Error::new("InvalidOAuthConfig"));
        }
        match url.scheme() {
            "https" => {}
            "http" if self.allow_http => {
                if self.api_key_env.is_some()
                    && !self.allow_http_credentials
                    && !matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"))
                {
                    return Err(Error::new("PlaintextCredentialsNotAllowed"));
                }
            }
            _ => return Err(Error::new("InvalidTransport")),
        }
        if let Some(name) = &self.api_key_env
            && (name.is_empty()
                || name.len() > 128
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        {
            return Err(Error::new("InvalidCredentialSource"));
        }
        Ok(())
    }
}

pub fn valid_text(text: &str, limit: usize) -> bool {
    !text.is_empty() && text.len() <= limit && !text.contains('\0')
}

pub fn resolve(base: &Path, path: &Path) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    if path.as_os_str().is_empty() || path.as_os_str().as_bytes().contains(&0) {
        return Err(Error::new("InvalidPath"));
    }
    let joined = if path.is_absolute() {
        path.to_owned()
    } else {
        base.join(path)
    };
    let mut result = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            other => result.push(other.as_os_str()),
        }
    }
    Ok(result)
}

pub fn read(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::new("NotRegularFile"));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(Error::new("InputLimit"));
    }
    std::str::from_utf8(&bytes).map_err(|_| Error::new("InvalidUtf8"))?;
    Ok(bytes)
}
