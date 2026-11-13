//! Consumer-facing resolved settings; no inheritance, merging, or host I/O.
use crate::{
    layer::{McpEntry, McpServer, ServerName, ToolDescriptions},
    prompts::Prompts,
    tree::Tree,
};
use lh_core::{conversation::Message, record::Frame};
use lh_core::{
    error::{Error, Fact, Result},
    json::{self, Int},
    media::Kind,
    model::{CacheTtl, Effort, Wire},
    policy::Policy,
    text,
    url::Url,
    usage::Cost,
};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// Bytes of a configuration file.
pub const LIMIT: usize = 1024 * 1024;
/// The longest silence allowed while waiting for a response or its next
/// chunk, in seconds.
pub const IDLE_TIMEOUT_S: u32 = 120;
/// Provider and model fields of the selected profile, resolved.
#[derive(Clone)]
pub struct Profile {
    pub endpoint: String,
    pub model: String,
    /// Model-specific metadata names the configured model, not a later
    /// `--model` override of the effective request model.
    pub(crate) configured_model: String,
    pub wire: Wire,
    pub api_key_command: Option<String>,
    pub max_tokens: Option<Int<1, { u32::MAX }>>,
    pub cache_ttl: Option<CacheTtl>,
    pub reasoning_effort: Option<Effort>,
    pub reasoning_efforts: Option<Vec<Effort>>,
    pub cost: Option<Cost>,
    pub context_tokens: Option<Int<1, 1_000_000_000>>,
    pub compact_threshold: Option<Int<1, 1_000_000_000>>,
    pub compaction: lh_core::compaction::Policy,
    pub command_output_bytes: Int<1024, 1_048_576>,
    pub media: Vec<Kind>,
    pub mcp: Vec<McpEntry>,
    pub agents: Vec<String>,
    pub max_running_agents: Int<1, 64>,
    pub extra_body: Option<Map<String, Value>>,
    pub shell: String,
}

/// The profile's prompts, selected servers, host paths, policy and limits.
#[derive(Clone)]
pub struct File {
    /// Each prompt's files; unset, the built-in prompt.
    pub rules: Option<Vec<PathBuf>>,
    pub compact: Option<Vec<PathBuf>>,
    pub tool_descriptions: ToolDescriptions,
    pub mcp_servers: BTreeMap<ServerName, McpServer>,
    pub absent_servers: Vec<String>,
    /// File-valued paths and the foreign directories confining them.
    pub confined: Vec<(PathBuf, PathBuf)>,
    /// The directories `load` reads as `NAME/PATH`, each name 1 to 64 of
    /// A-Z a-z 0-9 _ -.
    pub mounts: BTreeMap<String, crate::layer::Mount>,
    pub policy: Policy,
    pub ca_file: Option<PathBuf>,
    pub allow_http: bool,
    pub proxy_env: bool,
    pub command_timeout_s: Int<1, { lh_core::conversation::TIMEOUT_LIMIT }>,
    pub retry_budget_s: u32,
}
impl File {
    /// The default profile's host settings, without reading prompts or requiring
    /// a usable model id. Authentication must work before MODEL is filled in.
    pub fn read(tree: &Tree) -> Result<Self> {
        crate::read::shared(tree)
    }
}

impl Profile {
    /// Rates belong to the model actually requested, never a profile edited since.
    pub fn rates(&self, model: &str) -> Option<Cost> {
        self.cost.filter(|_| self.configured_model == model)
    }

    /// The MCP servers this profile shows, each once, in order.
    pub fn servers(&self) -> Vec<&str> {
        let mut servers: Vec<&str> = Vec::new();
        for entry in &self.mcp {
            if !servers.contains(&&*entry.server) {
                servers.push(&entry.server);
            }
        }
        servers
    }
    pub fn shows(&self, server: &str, tool: &str) -> bool {
        (self.mcp.iter()).any(|entry| *entry.server == *server && entry.tools.matches(tool))
    }
    pub(crate) fn effective_cache_ttl(&self) -> Option<CacheTtl> {
        (self.wire == Wire::AnthropicMessages).then(|| self.cache_ttl.unwrap_or_default())
    }
    /// Fields the wire needs or refuses: Claude needs `max_tokens` and takes
    /// no `none` or `minimal` effort; only Claude takes `cache_ttl`.
    fn validate_wire(&self) -> Result<()> {
        let claude = self.wire == Wire::AnthropicMessages;
        if claude && self.max_tokens.is_none() {
            return Err(Error::new("InvalidConfig").field("max_tokens"));
        }
        if !claude && self.cache_ttl.is_some() {
            return Err(Error::new("InvalidConfig").field("cache_ttl"));
        }
        let offered = |effort: &Effort| self.wire.efforts().contains(effort);
        if !self.reasoning_effort.iter().all(offered) {
            return Err(Error::new("InvalidConfig").field("reasoning_effort"));
        }
        if !self.reasoning_efforts.iter().flatten().all(offered) {
            return Err(Error::new("InvalidConfig").field("reasoning_efforts"));
        }

        Ok(())
    }
    /// The model's name, the effort allowlist, and the rates; a failure
    /// names its field.
    fn validate(&self) -> Result<()> {
        let efforts = self.reasoning_efforts.as_deref();
        let invalid = |field| Err(Error::new("InvalidConfig").field(field));
        if !text::valid(&self.model, 256) {
            return invalid("model");
        }
        // The default config's ChatGPT profile ships without a model: one
        // the provider would refuse is refused here, before any request.
        if self.model == "MODEL" {
            let fix = "set model to the provider's model id".into();
            return Err(Error::new("InvalidConfig")
                .field("model")
                .with(Fact::Detail("fix", fix)));
        }
        // A reply as long as the window leaves no room for the prompt.
        if let (Some(max), Some(window)) = (self.max_tokens, self.context_tokens)
            && max.0 >= window.0
        {
            return invalid("max_tokens");
        }
        if !efforts.is_none_or(|efforts| valid_efforts(efforts, self.reasoning_effort)) {
            return invalid("reasoning_efforts");
        }
        if !self.cost.is_none_or(|cost| cost.valid()) {
            return invalid("cost");
        }
        Ok(())
    }
    /// One credential source; plain HTTP only to a loopback host, unless
    /// allowed.
    fn validate_auth(&self, file: &File) -> Result<()> {
        let url = Url::endpoint(&self.endpoint).map_err(|e| e.field("endpoint"))?;
        if url.scheme == "http" && !file.allow_http && !loopback(&url) {
            return Err(Error::new("InvalidTransport").field("endpoint"));
        }
        let command = self.api_key_command.as_deref();
        if !command.is_none_or(|command| text::valid(command, 4096)) {
            return Err(Error::new("InvalidCredentialSource").field("api_key_command"));
        }
        Ok(())
    }
}

pub(crate) fn invalid_effort(offered: &[Effort]) -> Error {
    let labels = offered
        .iter()
        .map(|effort| effort.label())
        .collect::<Vec<_>>();
    let labels = match labels.is_empty() {
        true => "none".to_owned(),
        false => labels.join(", "),
    };
    Error::new("InvalidEffort").with(Fact::Detail("efforts", labels))
}
/// An allowlist without repeats that offers the profile default. An empty
/// allowlist means the model takes no effort setting.
fn valid_efforts(efforts: &[Effort], default: Option<Effort>) -> bool {
    efforts.len() <= Effort::ALL.len()
        && (efforts.iter().enumerate()).all(|(index, effort)| !efforts[..index].contains(effort))
        && default.is_none_or(|effort| efforts.contains(&effort))
}

/// One selected profile and the shared settings, with paths resolved.
#[derive(Clone)]
pub struct Config {
    pub name: String,
    /// Listed profile short names, in written order.
    pub profiles: Vec<String>,
    pub profile: Profile,
    /// The effort chosen over the profile's, if any: `/effort`, `--effort`,
    /// or a session's settings. [`Config::reasoning_effort`] is the one sent.
    pub effort: Option<Effort>,
    pub file: File,
    pub prompts: Prompts,
    /// The configuration file, which an error names.
    pub path: PathBuf,
    /// `--auto`: every call is allowed without consulting `policy`. A
    /// process flag, never a field of the configuration file, and it follows
    /// this process's turns, including the children they start.
    pub auto: bool,
}
impl Config {
    /// Read the selected profile and its reachable agents from the closed tree.
    /// The host supplies prompt reading; no command runs here.
    pub fn parse(
        path: &Path,
        tree: &Tree,
        profile: Option<&str>,
        prompts: impl Fn(&File) -> Result<Prompts>,
    ) -> Result<Self> {
        crate::read::parse(path, tree, profile, prompts)
    }

    /// Listed profile short names, in written order.
    pub fn names(tree: &Tree) -> Result<Vec<String>> {
        Ok(tree.profiles()?.into_iter().map(|(name, _)| name).collect())
    }

    pub fn validate(&self) -> Result<()> {
        let (file, profile) = (&self.file, &self.profile);
        profile.validate()?;
        profile.validate_auth(file)?;
        profile.validate_wire()?;
        let media = &profile.media;
        if (media.iter().enumerate()).any(|(index, kind)| media[..index].contains(kind)) {
            return Err(Error::new("InvalidConfig").field("media"));
        }
        let (servers, mcp) = (&file.mcp_servers, &profile.mcp);
        if let Some(entry) = mcp
            .iter()
            .find(|entry| !servers.contains_key(&*entry.server))
        {
            let name = entry.server.to_string();
            let error = Error::new("UnknownServer").with(Fact::Detail("server", name));
            return Err(error.field("mcp"));
        }
        if (mcp.iter().enumerate()).any(|(index, entry)| mcp[..index].contains(entry)) {
            return Err(Error::new("InvalidConfig").field("mcp"));
        }
        let bad_key =
            |key: &String| key.is_empty() || key.len() > 64 || lh_wire::reserved(profile.wire, key);
        if let Some(extra) = &profile.extra_body
            && (json::encode(extra, 4096).is_err() || extra.keys().any(bad_key))
        {
            return Err(Error::new("InvalidExtraBody"));
        }
        Ok(())
    }

    /// Effort values this profile offers: its allowlist, else all its wire
    /// takes.
    pub fn efforts(&self) -> &[Effort] {
        self.profile
            .reasoning_efforts
            .as_deref()
            .unwrap_or(self.profile.wire.efforts())
    }

    /// Apply an effort override, refusing values this profile does not offer
    /// and naming the ones it does.
    pub fn set_effort(&mut self, effort: Effort) -> Result<()> {
        if !self.efforts().contains(&effort) {
            return Err(invalid_effort(self.efforts()));
        }
        self.effort = Some(effort);
        Ok(())
    }

    /// The effort requests carry: the override, else the profile's.
    pub fn reasoning_effort(&self) -> Option<Effort> {
        self.effort.or(self.profile.reasoning_effort)
    }
}
fn loopback(url: &Url) -> bool {
    matches!(url.host.as_str(), "127.0.0.1" | "[::1]" | "localhost")
}
/// The portable provider frame. Previously used MCP and agent tools stay
/// declared even when a profile no longer offers new calls to them.
pub fn frame(cfg: &Config, messages: &[Message]) -> Frame {
    frame_with_tools(
        cfg,
        lh_core::conversation::used(messages, "mcp"),
        lh_core::conversation::used(messages, "agent"),
    )
}
/// Build the same frame from authoritative tool-usage facts without copying the
/// conversation into a view. Edits reset those facts in the sole History.
pub(crate) fn frame_with_tools(cfg: &Config, used_mcp: bool, used_agent: bool) -> Frame {
    let profile = &cfg.profile;
    let timeout = cfg.file.command_timeout_s.0;
    let mut tools = vec![lh_core::conversation::shell_schema(
        &cfg.prompts.shell,
        timeout,
        &profile.media,
        &cfg.prompts.mounts,
    )];
    if !profile.mcp.is_empty() || used_mcp {
        let servers = profile.servers();
        tools.push(lh_core::conversation::mcp_schema(
            &cfg.prompts.mcp,
            &servers,
            timeout,
        ));
    }
    if !profile.agents.is_empty() || used_agent {
        tools.push(lh_core::conversation::agent_schema(
            &cfg.prompts.agent,
            &profile.agents,
            profile.max_running_agents.0,
        ));
    }
    Frame {
        endpoint: profile.endpoint.clone(),
        wire: profile.wire,
        model: profile.model.clone(),
        effort: cfg.reasoning_effort(),
        max_tokens: profile.max_tokens.map(|n| n.0),
        instructions: cfg.prompts.instructions.clone(),

        tools,
        extra_body: profile.extra_body.clone(),
        cache_ttl: profile.effective_cache_ttl(),
    }
}
