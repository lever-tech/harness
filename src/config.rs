//! One configuration file: shared runtime settings plus named provider/model
//! profiles. Exactly one profile is selected per invocation.
use crate::{
    credentials,
    error::{Error, Result},
    json,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::Read,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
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

/// Reasoning effort sent to the provider. `Default` is explicit: the parameter
/// is omitted, which is also what an absent profile default means. `Disabled`
/// is the wire's explicit `none`; models with mandatory reasoning reject it.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    #[serde(rename = "default", alias = "off")]
    Default,
    #[serde(rename = "none")]
    Disabled,
    Minimal,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
    Max,
}
impl Effort {
    /// The OpenAI-compatible vocabulary, in picker order.
    pub const ALL: [Self; 8] = [
        Self::Default,
        Self::Disabled,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];
    pub fn parse(value: &str) -> Option<Self> {
        if value == "off" {
            return Some(Self::Default);
        }
        Self::ALL.into_iter().find(|effort| effort.label() == value)
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Disabled => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
    pub fn wire(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            other => Some(other.label()),
        }
    }
}

/// Local per-million-token USD rates for one profile, used only for a TUI
/// estimate when the provider does not report cost. Never a bill.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Cost {
    pub input_usd_per_million: f64,
    pub output_usd_per_million: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_usd_per_million: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_usd_per_million: Option<f64>,
}
impl Cost {
    fn validate(&self) -> Result<()> {
        let valid = |rate: f64| rate.is_finite() && (0.0..=MAX_RATE).contains(&rate);
        if !valid(self.input_usd_per_million)
            || !valid(self.output_usd_per_million)
            || self
                .cache_read_usd_per_million
                .is_some_and(|rate| !valid(rate))
            || self
                .cache_write_usd_per_million
                .is_some_and(|rate| !valid(rate))
        {
            return Err(Error::new("InvalidConfig"));
        }
        Ok(())
    }
}
const MAX_RATE: f64 = 1_000_000.0;

/// Provider and model fields of one named profile. Everything else in the file
/// is shared runtime configuration.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub endpoint: String,
    pub model: String,
    #[serde(default)]
    pub wire: Wire,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_dir: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<Effort>,
    /// Optional allowlist of efforts this model accepts, in picker order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_efforts: Option<Vec<Effort>>,
    /// Optional local rates for a cost estimate when the provider reports none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<Cost>,
    /// Context window, shown against the last response's tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra_body: Option<Map<String, Value>>,
}

/// The configuration file as written on disk.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    /// Profile used when no `--profile` is given; required when there is more
    /// than one profile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    pub profiles: BTreeMap<String, Profile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy: Option<PathBuf>,
    /// Unset means the directory harness starts in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PathBuf>,
    #[serde(default)]
    pub allow_http: bool,
    #[serde(default)]
    pub allow_http_credentials: bool,
    #[serde(default)]
    pub proxy_env: bool,
    /// Longest silence allowed while waiting for a response or its next chunk.
    #[serde(default = "idle_timeout")]
    pub idle_timeout_ms: u32,
    #[serde(default = "command_timeout")]
    pub command_timeout_ms: u32,
    /// Further attempts per model call after the first. Retries and
    /// continuations after a broken stream share this budget.
    #[serde(default = "retry_max")]
    pub retry_max: u32,
    /// First backoff delay; each further retry doubles it.
    #[serde(default = "retry_base")]
    pub retry_base_ms: u32,
    /// Upper bound on any single backoff delay.
    #[serde(default = "retry_ceiling")]
    pub retry_max_ms: u32,
}

/// One selected profile merged with the shared settings.
#[derive(Clone)]
pub struct Config {
    pub profile: String,
    pub profiles: Vec<String>,
    pub endpoint: String,
    pub model: String,
    pub wire: Wire,
    pub api_key_env: Option<String>,
    pub credential: Option<String>,
    pub auth_dir: Option<PathBuf>,
    pub instructions: Option<PathBuf>,
    pub policy: Option<PathBuf>,
    pub cwd: PathBuf,
    pub shell: Option<PathBuf>,
    pub ca_file: Option<PathBuf>,
    pub allow_http: bool,
    pub allow_http_credentials: bool,
    pub proxy_env: bool,
    pub max_tokens: Option<u32>,
    pub reasoning_effort: Option<Effort>,
    pub reasoning_efforts: Option<Vec<Effort>>,
    pub cost: Option<Cost>,
    pub context_tokens: Option<u64>,
    pub extra_body: Option<Map<String, Value>>,
    pub idle_timeout_ms: u32,
    pub command_timeout_ms: u32,
    pub retry_max: u32,
    pub retry_base_ms: u32,
    pub retry_max_ms: u32,
}
fn idle_timeout() -> u32 {
    120_000
}
fn retry_max() -> u32 {
    4
}
fn command_timeout() -> u32 {
    60_000
}
fn retry_base() -> u32 {
    500
}
fn retry_ceiling() -> u32 {
    8_000
}

impl Config {
    pub fn load(path: &Path, profile: Option<&str>, model: Option<&str>) -> Result<Self> {
        let path = resolve(&std::env::current_dir()?, path)?;
        let file: File = json::parse(&uncomment(&read(&path, 1024 * 1024)?))?;
        let base = path.parent().ok_or(Error::new("InvalidPath"))?;
        Self::from_file(file, profile, model, base)
    }

    /// Merge the selected profile with the shared settings. `base` is the
    /// configuration file's directory; relative paths resolve against it.
    pub fn from_file(
        file: File,
        profile: Option<&str>,
        model: Option<&str>,
        base: &Path,
    ) -> Result<Self> {
        let name = select(&file, profile)?;
        let entry = file
            .profiles
            .get(&name)
            .ok_or(Error::new("UnknownProfile"))?;
        let mut config = Self {
            profile: name,
            profiles: file.profiles.keys().cloned().collect(),
            endpoint: entry.endpoint.clone(),
            model: entry.model.clone(),
            wire: entry.wire,
            api_key_env: entry.api_key_env.clone(),
            credential: entry.credential.clone(),
            auth_dir: entry.auth_dir.clone(),
            instructions: file.instructions.clone(),
            policy: file.policy.clone(),
            cwd: match &file.cwd {
                Some(cwd) if cwd.as_os_str().is_empty() => {
                    return Err(Error::new("InvalidConfig"));
                }
                Some(cwd) => resolve(base, cwd)?,
                None => std::env::current_dir()?,
            },
            shell: file.shell.clone(),
            ca_file: file.ca_file.clone(),
            allow_http: file.allow_http,
            allow_http_credentials: file.allow_http_credentials,
            proxy_env: file.proxy_env,
            max_tokens: entry.max_tokens,
            reasoning_effort: entry.reasoning_effort,
            reasoning_efforts: entry.reasoning_efforts.clone(),
            cost: entry.cost,
            context_tokens: entry.context_tokens,
            extra_body: entry.extra_body.clone(),
            idle_timeout_ms: file.idle_timeout_ms,
            command_timeout_ms: file.command_timeout_ms,
            retry_max: file.retry_max,
            retry_base_ms: file.retry_base_ms,
            retry_max_ms: file.retry_max_ms,
        };
        if let Some(model) = model {
            config.model = model.into();
        }
        config.validate()?;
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
        if !valid_text(&self.model, 256)
            || !(1..=600_000).contains(&self.idle_timeout_ms)
            || !(1..=300_000).contains(&self.command_timeout_ms)
            || self.retry_max > 16
            || !(1..=60_000).contains(&self.retry_base_ms)
            || !(self.retry_base_ms..=600_000).contains(&self.retry_max_ms)
            || self.max_tokens.is_some_and(|n| !(1..=65536).contains(&n))
            || self
                .context_tokens
                .is_some_and(|n| !(1..=1_000_000_000).contains(&n))
        {
            return Err(Error::new("InvalidConfig"));
        }
        if let Some(efforts) = &self.reasoning_efforts
            && (efforts.is_empty()
                || efforts.len() > Effort::ALL.len()
                || efforts
                    .iter()
                    .enumerate()
                    .any(|(index, effort)| efforts[..index].contains(effort))
                || self
                    .reasoning_effort
                    .is_some_and(|effort| !efforts.contains(&effort)))
        {
            return Err(Error::new("InvalidConfig"));
        }
        if let Some(cost) = &self.cost {
            cost.validate()?;
        }
        let url = endpoint_url(&self.endpoint)?;
        if self.auth_dir.is_some()
            && (self.wire != Wire::OpenaiResponses
                || self.endpoint != CODEX_ENDPOINT
                || self.api_key_env.is_some()
                || self.allow_http
                || self.allow_http_credentials
                || self.max_tokens.is_some()
                || self.extra_body.is_some())
        {
            return Err(Error::new("InvalidOAuthConfig"));
        }
        match url.scheme() {
            "https" => {}
            "http" if self.allow_http => {
                if (self.api_key_env.is_some() || self.credential.is_some())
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
        if self.credential.is_some() && (self.api_key_env.is_some() || self.auth_dir.is_some()) {
            return Err(Error::new("InvalidCredentialSource"));
        }
        if let Some(name) = &self.credential
            && !credentials::valid_name(name)
        {
            return Err(Error::new("InvalidCredentialSource"));
        }
        if let Some(extra) = &self.extra_body
            && (json::encode(extra, 4096).is_err()
                || extra
                    .keys()
                    .any(|key| key.is_empty() || key.len() > 64 || reserved(self.wire, key)))
        {
            return Err(Error::new("InvalidExtraBody"));
        }
        Ok(())
    }

    /// Effort values this profile offers: its allowlist, else the full
    /// OpenAI-compatible vocabulary.
    pub fn efforts(&self) -> &[Effort] {
        self.reasoning_efforts.as_deref().unwrap_or(&Effort::ALL)
    }

    /// Apply an effort override, refusing values this profile does not offer.
    pub fn set_effort(&mut self, effort: Effort) -> Result<()> {
        if !self.efforts().contains(&effort) {
            return Err(Error::new("InvalidEffort"));
        }
        self.reasoning_effort = Some(effort);
        Ok(())
    }
}

/// Where the interactive commands keep their files, from the XDG variables or
/// else `HOME`. Relative values are ignored, as the XDG spec requires.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Paths {
    pub config: PathBuf,
    pub sessions: PathBuf,
    pub credentials: PathBuf,
}
impl Paths {
    pub fn discover() -> Result<Self> {
        let var = |name| std::env::var_os(name).map(PathBuf::from);
        Self::from(var("XDG_CONFIG_HOME"), var("XDG_STATE_HOME"), var("HOME"))
    }
    fn from(
        config: Option<PathBuf>,
        state: Option<PathBuf>,
        home: Option<PathBuf>,
    ) -> Result<Self> {
        let home = home.filter(|path| path.is_absolute());
        let root = |xdg: Option<PathBuf>, fallback: &str, error| {
            xdg.filter(|path| path.is_absolute())
                .or_else(|| home.as_ref().map(|home| home.join(fallback)))
                .map(|root| root.join("harness"))
                .ok_or(Error::new(error))
        };
        let config = root(config, ".config", "ConfigPathUnavailable")?;
        let state = root(state, ".local/state", "StatePathUnavailable")?;
        Ok(Self {
            config: config.join("config.json"),
            sessions: state.join("sessions"),
            credentials: state.join("credentials"),
        })
    }
}

/// Blank out whole-line `//` comments. A JSON string cannot hold a raw
/// newline, so such a line is never inside one; line numbers stay intact.
fn uncomment(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        if line.trim_ascii_start().starts_with(b"//") {
            out.extend(line.ends_with(b"\n").then_some(b'\n'));
        } else {
            out.extend_from_slice(line);
        }
    }
    out
}

const TEMPLATE: &str = r#"// harness configuration: JSON plus whole-line // comments.
// Every field is described in the README under "Configuration".
{
  "profiles": {
    "main": {
      // Any OpenAI-compatible chat completions URL.
      "endpoint": "https://openrouter.ai/api/v1/chat/completions",
      "model": "MODEL",
      // Store the key first: harness auth add main --endpoint URL
      "credential": "main"
      // Optional: "context_tokens": 200000, "reasoning_effort": "high",
      // "cost": {"input_usd_per_million": 1.0, "output_usd_per_million": 2.0}
    }
    // ChatGPT subscription: harness auth login --auth-dir DIR, then
    // "chatgpt": {"endpoint": "https://chatgpt.com/backend-api/codex/responses",
    //   "wire": "openai_responses", "auth_dir": "DIR", "model": "MODEL"}
  },
  // With several profiles, "default" names the one used without --profile.
  // Shell commands are checked against this policy; it starts ask-only.
  "policy": "policy.json"
}
"#;

/// Write a starter configuration and an ask-only policy beside it. Existing
/// files are never replaced; either one existing writes nothing.
pub fn init(path: &Path) -> Result<PathBuf> {
    let parent = path.parent().ok_or(Error::new("InvalidPath"))?;
    let policy = parent.join("policy.json");
    for path in [path, &policy] {
        if std::fs::symlink_metadata(path).is_ok() {
            return Err(Error::new("PathAlreadyExists"));
        }
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let create = |path: &Path, text: &str| -> Result<()> {
        use std::io::Write;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?
            .write_all(text.as_bytes())?;
        Ok(())
    };
    create(
        &policy,
        "{\"version\": 1, \"fallback\": \"ask\", \"fragments\": []}\n",
    )?;
    create(path, TEMPLATE)?;
    Ok(policy)
}

/// Why a configuration file fails to parse, with its line and column. Config
/// holds no secrets, so the parser's message is safe to show.
pub fn explain(path: &Path) -> Option<String> {
    let bytes = uncomment(&read(path, 1024 * 1024).ok()?);
    let error = serde_json::from_slice::<File>(&bytes).err()?;
    Some(format!("{}: {error}", path.display()))
}

/// The profile named by `--profile`, else the file default, else the only one.
fn select(file: &File, requested: Option<&str>) -> Result<String> {
    if file.profiles.is_empty() {
        return Err(Error::new("MissingProfile"));
    }
    if file
        .profiles
        .keys()
        .any(|name| !credentials::valid_name(name))
    {
        return Err(Error::new("InvalidProfile"));
    }
    if let Some(name) = requested {
        if !credentials::valid_name(name) {
            return Err(Error::new("InvalidProfile"));
        }
        return file
            .profiles
            .contains_key(name)
            .then(|| name.to_owned())
            .ok_or(Error::new("UnknownProfile"));
    }
    if let Some(name) = &file.default {
        if !credentials::valid_name(name) {
            return Err(Error::new("InvalidProfile"));
        }
        return file
            .profiles
            .contains_key(name)
            .then(|| name.clone())
            .ok_or(Error::new("UnknownProfile"));
    }
    if file.profiles.len() == 1 {
        return Ok(file.profiles.keys().next().unwrap().clone());
    }
    Err(Error::new("MissingProfile"))
}

/// Body fields the harness writes itself; `extra_body` may not replace them.
fn reserved(wire: Wire, key: &str) -> bool {
    match wire {
        Wire::ChatCompletions => matches!(
            key,
            "model"
                | "messages"
                | "stream"
                | "stream_options"
                | "max_tokens"
                | "tools"
                | "reasoning_effort"
        ),
        Wire::OpenaiResponses => matches!(
            key,
            "model"
                | "instructions"
                | "input"
                | "stream"
                | "store"
                | "include"
                | "parallel_tool_calls"
                | "tools"
                | "max_output_tokens"
                | "reasoning"
        ),
    }
}

pub fn valid_text(text: &str, limit: usize) -> bool {
    !text.is_empty() && text.len() <= limit && !text.contains('\0')
}

/// URL shape shared by configuration endpoints and stored credentials.
pub fn endpoint_url(endpoint: &str) -> Result<url::Url> {
    if endpoint.len() > 4096 {
        return Err(Error::new("InvalidEndpoint"));
    }
    let url = url::Url::parse(endpoint).map_err(|_| Error::new("InvalidEndpoint"))?;
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::new("InvalidEndpoint"));
    }
    Ok(url)
}

/// What a stored credential may be bound to: HTTPS, or plaintext loopback.
pub fn credential_endpoint(endpoint: &str) -> Result<url::Url> {
    let url = endpoint_url(endpoint)?;
    match url.scheme() {
        "https" => Ok(url),
        "http" if matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost")) => Ok(url),
        "http" => Err(Error::new("PlaintextCredentialsNotAllowed")),
        _ => Err(Error::new("InvalidTransport")),
    }
}

/// Whether two endpoints name the same scheme/host/port origin.
pub fn same_origin(a: &str, b: &str) -> Result<bool> {
    Ok(endpoint_url(a)?.origin() == endpoint_url(b)?.origin())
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config(value: Value) -> Result<Config> {
        Config::from_file(
            serde_json::from_value(value).map_err(|_| Error::new("InvalidJson"))?,
            None,
            None,
            Path::new("/tmp"),
        )
    }

    fn one(extra: Value) -> Result<Config> {
        config(json!({
            "profiles": {"fixture": {
                "endpoint": "https://provider.invalid/v1/chat/completions",
                "model": "m",
                "extra_body": extra,
            }},
        }))
    }

    #[test]
    fn a_single_profile_needs_no_default_and_a_selected_profile_overrides_it() {
        let file = json!({
            "default": "second",
            "profiles": {
                "first": {"endpoint": "https://first.invalid/v1/chat/completions", "model": "one"},
                "second": {"endpoint": "https://second.invalid/v1/chat/completions", "model": "two"},
            },
        });
        let selected = Config::from_file(
            serde_json::from_value(file.clone()).unwrap(),
            Some("first"),
            Some("override"),
            Path::new("/tmp"),
        )
        .unwrap();
        assert_eq!(selected.profile, "first");
        assert_eq!(selected.profiles, vec!["first", "second"]);
        assert_eq!(selected.model, "override");
        let fallback = config(file).unwrap();
        assert_eq!(fallback.profile, "second");
        assert_eq!(fallback.model, "two");
        let single = config(json!({
            "profiles": {"only": {"endpoint": "https://only.invalid/v1/chat/completions", "model": "m"}},
        }))
        .unwrap();
        assert_eq!(single.profile, "only");
    }

    #[test]
    fn profile_selection_is_strict() {
        let file = json!({
            "profiles": {
                "one": {"endpoint": "https://one.invalid/v1/chat/completions", "model": "m"},
                "two": {"endpoint": "https://two.invalid/v1/chat/completions", "model": "m"},
            },
        });
        let choose = |profile: Option<&str>| {
            Config::from_file(
                serde_json::from_value(file.clone()).unwrap(),
                profile,
                None,
                Path::new("/tmp"),
            )
            .err()
            .unwrap()
            .name()
        };
        assert_eq!(choose(None), "MissingProfile");
        assert_eq!(choose(Some("three")), "UnknownProfile");
        assert_eq!(choose(Some("bad name")), "InvalidProfile");
        assert_eq!(
            config(
                json!({"profiles": {"bad name": {"endpoint": "https://x.invalid/a", "model": "m"}}})
            )
            .err()
            .unwrap()
            .name(),
            "InvalidProfile"
        );
        assert_eq!(
            config(json!({"default": "gone", "profiles": {"one": {"endpoint": "https://x.invalid/a", "model": "m"}}}))
                .err()
                .unwrap()
                .name(),
            "UnknownProfile"
        );
        assert_eq!(
            config(json!({"profiles": {}})).err().unwrap().name(),
            "MissingProfile"
        );
        assert_eq!(
            config(json!({"profiles": {"one": {"endpoint": "https://x.invalid/a", "model": "m"}}, "endpoint": "https://x.invalid/a"}))
                .err()
                .unwrap()
                .name(),
            "InvalidJson"
        );
    }

    #[test]
    fn extra_body_is_bounded_and_cannot_replace_harness_fields() {
        one(json!({"provider": {"only": ["inference-net"]}, "metadata": {"trace": "t"}})).unwrap();
        one(json!({})).unwrap();
        for extra in [
            json!({"model": "other"}),
            json!({"messages": []}),
            json!({"stream": false}),
            json!({"stream_options": {}}),
            json!({"max_tokens": 1}),
            json!({"tools": []}),
            json!({"reasoning_effort": "low"}),
            json!({"": 1}),
            json!({"key": "x".repeat(5000)}),
        ] {
            assert_eq!(
                one(extra.clone()).err().unwrap().name(),
                "InvalidExtraBody",
                "{extra}"
            );
        }
        let responses = config(json!({
            "profiles": {"fixture": {
                "endpoint": "https://provider.invalid/v1/responses",
                "model": "m",
                "wire": "openai_responses",
                "extra_body": {"input": []},
            }},
        }));
        assert_eq!(responses.err().unwrap().name(), "InvalidExtraBody");
        let reasoning = config(json!({
            "profiles": {"fixture": {
                "endpoint": "https://provider.invalid/v1/responses",
                "model": "m",
                "wire": "openai_responses",
                "extra_body": {"reasoning": {"effort": "high"}},
            }},
        }));
        assert_eq!(reasoning.err().unwrap().name(), "InvalidExtraBody");
        let oauth = config(json!({
            "profiles": {"fixture": {
                "endpoint": CODEX_ENDPOINT,
                "model": "m",
                "wire": "openai_responses",
                "auth_dir": "/tmp/auth",
                "extra_body": {"provider": {}},
            }},
        }));
        assert_eq!(oauth.err().unwrap().name(), "InvalidOAuthConfig");
    }

    #[test]
    fn reasoning_effort_is_typed_and_optional() {
        for (text, effort) in [
            ("default", Effort::Default),
            ("off", Effort::Default),
            ("none", Effort::Disabled),
            ("minimal", Effort::Minimal),
            ("low", Effort::Low),
            ("medium", Effort::Medium),
            ("high", Effort::High),
            ("xhigh", Effort::XHigh),
            ("max", Effort::Max),
        ] {
            assert_eq!(Effort::parse(text), Some(effort));
            let cfg = config(json!({"profiles": {"a": {
                "endpoint": "https://provider.invalid/x",
                "model": "m",
                "reasoning_effort": text,
            }}}))
            .unwrap();
            assert_eq!(cfg.reasoning_effort, Some(effort));
        }
        assert_eq!(Effort::parse("extreme"), None);
        assert_eq!(
            config(json!({"profiles": {"a": {"endpoint": "https://provider.invalid/x", "model": "m", "reasoning_effort": "extreme"}}}))
                .err()
                .unwrap()
                .name(),
            "InvalidJson"
        );
        assert_eq!(
            config(
                json!({"profiles": {"a": {"endpoint": "https://provider.invalid/x", "model": "m"}}})
            )
            .unwrap()
            .reasoning_effort,
            None
        );
    }

    #[test]
    fn effort_allowlist_bounds_the_picker_and_overrides() {
        let mut cfg = config(json!({"profiles": {"a": {
            "endpoint": "https://provider.invalid/x",
            "model": "m",
            "reasoning_effort": "low",
            "reasoning_efforts": ["default", "low", "high"],
        }}}))
        .unwrap();
        assert_eq!(cfg.efforts(), &[Effort::Default, Effort::Low, Effort::High]);
        cfg.set_effort(Effort::High).unwrap();
        assert_eq!(cfg.reasoning_effort, Some(Effort::High));
        assert_eq!(
            cfg.set_effort(Effort::Max).unwrap_err().name(),
            "InvalidEffort"
        );
        let full = config(
            json!({"profiles": {"a": {"endpoint": "https://provider.invalid/x", "model": "m"}}}),
        )
        .unwrap();
        assert_eq!(full.efforts(), &Effort::ALL);
        for profile in [
            json!({"reasoning_efforts": []}),
            json!({"reasoning_efforts": ["low", "low"]}),
            json!({"reasoning_effort": "max", "reasoning_efforts": ["low", "high"]}),
        ] {
            let mut profile = profile.as_object().unwrap().clone();
            profile.insert("endpoint".into(), json!("https://provider.invalid/x"));
            profile.insert("model".into(), json!("m"));
            assert_eq!(
                config(json!({"profiles": {"a": profile}}))
                    .err()
                    .unwrap()
                    .name(),
                "InvalidConfig"
            );
        }
    }

    #[test]
    fn cost_rates_are_bounded_and_optional() {
        let cfg = config(json!({"profiles": {"a": {
            "endpoint": "https://provider.invalid/x",
            "model": "m",
            "cost": {
                "input_usd_per_million": 1.0,
                "output_usd_per_million": 2.0,
                "cache_read_usd_per_million": 0.1,
                "cache_write_usd_per_million": 1.0,
            },
        }}}))
        .unwrap();
        assert_eq!(cfg.cost.unwrap().cache_read_usd_per_million, Some(0.1));
        let minimal = config(json!({"profiles": {"a": {
            "endpoint": "https://provider.invalid/x",
            "model": "m",
            "cost": {"input_usd_per_million": 0.0, "output_usd_per_million": 0.0},
        }}}))
        .unwrap();
        assert_eq!(minimal.cost.unwrap().cache_write_usd_per_million, None);
        for cost in [
            json!({"input_usd_per_million": -1.0, "output_usd_per_million": 1.0}),
            json!({"input_usd_per_million": 1.0, "output_usd_per_million": 1.0, "cache_read_usd_per_million": -0.1}),
        ] {
            assert_eq!(
                config(json!({"profiles": {"a": {
                    "endpoint": "https://provider.invalid/x",
                    "model": "m",
                    "cost": cost,
                }}}))
                .err()
                .unwrap()
                .name(),
                "InvalidConfig"
            );
        }
        for cost in [
            json!({"input_usd_per_million": 1.0}),
            json!({"input_usd_per_million": 1.0, "output_usd_per_million": 1.0, "unknown": 1}),
        ] {
            assert_eq!(
                config(json!({"profiles": {"a": {
                    "endpoint": "https://provider.invalid/x",
                    "model": "m",
                    "cost": cost,
                }}}))
                .err()
                .unwrap()
                .name(),
                "InvalidJson"
            );
        }
    }

    #[test]
    fn shared_settings_apply_to_every_profile_and_credentials_are_strict() {
        let cfg = config(json!({
            "default": "https",
            "profiles": {
                "https": {"endpoint": "https://provider.invalid/v1/chat/completions", "model": "m", "credential": "provider"},
                "plain": {"endpoint": "http://127.0.0.1:8080/v1/chat/completions", "model": "m"},
            },
            "allow_http": true,
            "allow_http_credentials": true,
            "policy": "policy.json",
        }))
        .unwrap();
        assert_eq!(cfg.profile, "https");
        assert!(cfg.allow_http);
        assert!(cfg.allow_http_credentials);
        assert_eq!(cfg.policy, Some(PathBuf::from("/tmp/policy.json")));
        assert_eq!(
            Config::from_file(
                serde_json::from_value(json!({
                    "profiles": {
                        "a": {"endpoint": "https://provider.invalid/v1/chat/completions", "model": "m", "credential": "provider"},
                        "b": {"endpoint": "https://provider.invalid/v1/chat/completions", "model": "m", "api_key_env": "KEY"},
                    },
                }))
                .unwrap(),
                Some("a"),
                None,
                Path::new("/tmp"),
            )
            .unwrap()
            .credential
            .as_deref(),
            Some("provider")
        );
        for bad in [
            json!({"profiles": {"a": {"endpoint": "https://provider.invalid/v1/chat/completions", "model": "m", "credential": "provider", "api_key_env": "KEY"}}}),
            json!({"profiles": {"a": {"endpoint": "https://provider.invalid/v1/chat/completions", "model": "m", "api_key_env": "bad name"}}}),
            json!({"profiles": {"a": {"endpoint": "https://provider.invalid/v1/chat/completions", "model": "m", "max_tokens": 0}}}),
            json!({"profiles": {"a": {"endpoint": "ftp://provider.invalid/x", "model": "m"}}}),
            json!({"profiles": {"a": {"endpoint": "http://provider.invalid/x", "model": "m", "credential": "provider"}}}),
            json!({"profiles": {"a": {"endpoint": "https://provider.invalid/x", "model": ""}}}),
        ] {
            assert!(config(bad.clone()).is_err(), "{bad}");
        }
        assert_eq!(
            config(json!({"profiles": {"a": {"endpoint": "https://provider.invalid/x", "model": "m", "max_tokens": 65537}}}))
                .err()
                .unwrap()
                .name(),
            "InvalidConfig"
        );
    }

    #[test]
    fn comments_blank_whole_lines_only() {
        let text = b"// head\n{\n  // note\n  \"a\": \"// kept\" // not a comment\n}\n";
        let out = uncomment(text);
        assert_eq!(out.len(), text.len() - 16);
        assert_eq!(out.iter().filter(|&&b| b == b'\n').count(), 5);
        assert!(json::parse::<Value>(&out).is_err());
        let text = b"{\n  // note\n  \"a\": \"// kept\"\n}";
        let value: Value = json::parse(&uncomment(text)).unwrap();
        assert_eq!(value["a"], "// kept");
    }

    #[test]
    fn init_template_loads_and_defaults_cwd_to_the_start_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("harness/config.json");
        let policy = init(&path).unwrap();
        assert_eq!(init(&path).err().unwrap().name(), "PathAlreadyExists");
        assert!(explain(&path).is_none());
        let cfg = Config::load(&path, None, None).unwrap();
        assert_eq!(cfg.profile, "main");
        assert_eq!(cfg.credential.as_deref(), Some("main"));
        assert_eq!(cfg.policy.as_deref(), Some(policy.as_path()));
        assert_eq!(cfg.cwd, std::env::current_dir().unwrap());
        crate::policy::Policy::new(&read(&policy, 1024).unwrap()).unwrap();
    }

    #[test]
    fn context_tokens_are_bounded_and_explicit_cwd_is_relative_to_the_file() {
        let profile = |tokens: u64| {
            json!({"profiles": {"p": {"endpoint": "https://p.invalid/v1/chat/completions",
                "model": "m", "context_tokens": tokens}}, "cwd": "."})
        };
        let cfg = config(profile(200_000)).unwrap();
        assert_eq!(cfg.context_tokens, Some(200_000));
        assert_eq!(cfg.cwd, Path::new("/tmp"));
        for tokens in [0, 1_000_000_001] {
            assert_eq!(
                config(profile(tokens)).err().unwrap().name(),
                "InvalidConfig"
            );
        }
        let mut empty = profile(1);
        empty["cwd"] = json!("");
        assert_eq!(config(empty).err().unwrap().name(), "InvalidConfig");
    }

    #[test]
    fn xdg_paths_win_over_home_and_relative_values_are_ignored() {
        let path = |p: &str| Some(PathBuf::from(p));
        let paths = Paths::from(path("/xdg/config"), path("relative"), path("/home/t")).unwrap();
        assert_eq!(paths.config, Path::new("/xdg/config/harness/config.json"));
        assert_eq!(
            paths.sessions,
            Path::new("/home/t/.local/state/harness/sessions")
        );
        assert_eq!(
            paths.credentials,
            Path::new("/home/t/.local/state/harness/credentials")
        );
        let paths = Paths::from(None, None, path("/home/t")).unwrap();
        assert_eq!(
            paths.config,
            Path::new("/home/t/.config/harness/config.json")
        );
        assert!(Paths::from(None, None, path("relative")).is_err());
        assert!(Paths::from(path("/c"), None, None).is_err());
    }

    #[test]
    fn explain_names_the_file_field_and_line() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        std::fs::write(&path, "// old format\n{\n  \"version\": 1\n}\n").unwrap();
        assert_eq!(
            Config::load(&path, None, None).err().unwrap().name(),
            "InvalidJson"
        );
        let text = explain(&path).unwrap();
        assert!(text.starts_with(&path.display().to_string()), "{text}");
        assert!(text.contains("unknown field `version`"), "{text}");
        assert!(text.contains("line 3"), "{text}");
    }
}
