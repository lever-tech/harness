//! The settings a configuration gives once merged: the selected profile
//! over the file over the default, checked, and split into the shared
//! settings, the profile's, and the views'.
use crate::{
    document::{Document, fold},
    layer::{
        FILE_ONLY, Layer, McpEntry, McpServer, PROFILE_ONLY, PromptCache, ServerName,
        ToolDescriptions, builtin, keys_over_builtin,
    },
    prompts::Prompts,
};
use lh_core::{
    color::Colors,
    command::Aliases,
    error::{Error, Fact, Result},
    json::{self, Int},
    keys::Bindings,
    media::Kind,
    policy::Policy,
    text,
    url::Url,
    usage::Cost,
    warming,
    wire::{CacheTtl, Effort, Wire},
};
use lh_core::{conversation::Message, record::Frame};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Bytes of a configuration file.
pub const LIMIT: usize = 1024 * 1024;
/// Further attempts per model call; retries and continuations after a broken
/// stream share them, and the waits double from 0.5s to 8s.
pub const RETRY_MAX: u32 = 4;
/// The longest silence allowed while waiting for a response or its next
/// chunk, in seconds.
pub const IDLE_TIMEOUT_S: u32 = 120;
/// Refuse a file-level field only a profile may set: a file-level `rules`
/// would be a default no model wrote, and a file-level shell a program no
/// profile named.
fn profile_only(file: &Layer) -> Result<()> {
    match PROFILE_ONLY.into_iter().find(|field| file.sets(field)) {
        Some(field) => Err(Error::new("InvalidConfig").field(field)),
        None => Ok(()),
    }
}
/// Provider and model fields of the selected profile, merged.
#[derive(Clone)]
pub struct Profile {
    pub endpoint: String,
    pub model: String,
    /// Model-specific metadata names the configured model, not a later
    /// `--model` override of the effective request model.
    configured_model: String,
    pub wire: Wire,
    pub api_key_command: Option<String>,
    pub max_tokens: Option<Int<1, { u32::MAX }>>,
    pub cache_ttl: Option<CacheTtl>,
    pub prompt_cache: Option<PromptCache>,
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

/// The rest of the settings, merged: the file's, the profile's over them,
/// and the default's under both.
#[derive(Clone)]
pub struct File {
    pub cache_warming: warming::Mode,
    /// Each prompt's files; unset, the built-in prompt.
    pub rules: Option<Vec<PathBuf>>,
    pub compact: Option<Vec<PathBuf>>,
    pub tool_descriptions: ToolDescriptions,
    pub mcp_servers: BTreeMap<ServerName, McpServer>,
    /// The directories `load` reads as `NAME/PATH`, each name 1 to 64 of
    /// A-Z a-z 0-9 _ -.
    pub mounts: BTreeMap<String, crate::layer::Mount>,
    pub policy: Policy,
    pub ca_file: Option<PathBuf>,
    pub allow_http: bool,
    pub proxy_env: bool,
    pub command_timeout_s: Int<1, { lh_core::conversation::TIMEOUT_LIMIT }>,
    pub tracing: bool,
    /// Further attempts per model call: [`RETRY_MAX`], which no file sets. An
    /// offline evaluation sets 0 to bound what a failing provider costs.
    pub retry_max: u32,
}
/// What the views take: the colours, the keys and the commands' other names,
/// and whether to notify. The runtime and the
/// engine read none of it.
#[derive(Clone)]
pub struct UiSettings {
    pub colors: Colors,
    pub keys: Bindings,
    pub commands: Aliases,
    pub notify: bool,
}
/// The mounts, each named as a server is: a name `load` can spell.
fn mounts(
    mounts: Option<BTreeMap<String, crate::layer::Mount>>,
) -> Result<BTreeMap<String, crate::layer::Mount>> {
    let mounts = mounts.unwrap_or_default();
    match mounts
        .keys()
        .all(|name| lh_core::conversation::server_named(name))
    {
        true => Ok(mounts),
        false => Err(Error::new("InvalidMountName").field("mounts")),
    }
}
/// A field the merged layers must set: the default sets all but the
/// endpoint and model.
fn need<T>(value: Option<T>, field: &'static str) -> Result<T> {
    value.ok_or_else(|| Error::new("InvalidConfig").field(field))
}
/// A shell command: some text, at most 4096 bytes, without a NUL.
fn shell(command: Option<String>) -> Result<String> {
    let command = need(command, "shell")?;
    match command.trim().is_empty() || command.len() > 4096 || command.contains('\0') {
        true => Err(Error::new("InvalidConfig").field("shell")),
        false => Ok(command),
    }
}
impl File {
    fn take(layer: &mut Layer) -> Result<Self> {
        Ok(Self {
            cache_warming: need(layer.cache_warming, "cache_warming")?,
            rules: layer.rules.take(),
            compact: layer.compact.take(),
            tool_descriptions: layer.tool_descriptions.take().unwrap_or_default(),
            mcp_servers: layer.mcp_servers.take().unwrap_or_default(),
            mounts: mounts(layer.mounts.take())?,
            policy: layer.policy.take().unwrap_or_default(),
            ca_file: layer.ca_file.take(),
            allow_http: layer.allow_http.unwrap_or_default(),
            proxy_env: layer.proxy_env.unwrap_or_default(),
            command_timeout_s: need(layer.command_timeout_s, "command_timeout_s")?,
            tracing: need(layer.tracing, "tracing")?,
            retry_max: RETRY_MAX,
        })
    }
    /// The shared settings of the documents without a profile, for a command
    /// that needs none: refused as `parse` refuses them, views' fields
    /// included.
    pub fn shared(documents: &[Document]) -> Result<Self> {
        let mut layer = fold(documents);
        layer.profiles = None;
        layer.keys = Some(keys_over_builtin(layer.keys.take()));
        profile_only(&layer)?;
        let mut merged = layer.over(builtin());
        let file = Self::take(&mut merged)?;
        UiSettings::take(&mut merged)?;
        Ok(file)
    }
}
impl UiSettings {
    fn take(layer: &mut Layer) -> Result<Self> {
        Ok(Self {
            colors: layer.colors.take().unwrap_or_default(),
            keys: Bindings::parse(
                &(layer.keys.take().unwrap_or_default().into_iter())
                    .map(|(key, chain)| (key, chain.names()))
                    .collect(),
            )?,
            commands: Aliases::new(&layer.commands.take().unwrap_or_default())?,
            notify: need(layer.notify, "notify")?,
        })
    }
}
impl Profile {
    /// Rates belong to the model actually requested, never a profile edited since.
    pub fn rates(&self, model: &str) -> Option<Cost> {
        self.cost.filter(|_| self.configured_model == model)
    }

    fn take(layer: &mut Layer) -> Result<Self> {
        let endpoint = need(layer.endpoint.take(), "endpoint")?;
        let model = need(layer.model.take(), "model")?;
        let max_tokens = layer.max_tokens;
        let context_tokens = layer.context_tokens;
        // The window less its reserve; `validate` refuses a reply that
        // fills the window.
        let reserve = need(layer.compact_reserve, "compact_reserve")?.0;
        let room = context_tokens.map(|window| Int(window.0.saturating_sub(reserve).max(1)));
        let compaction = layer.compaction.take().unwrap_or_default();
        compaction
            .check()
            .map_err(|error| error.field("compaction"))?;
        Ok(Self {
            compaction,
            endpoint,
            configured_model: model.clone(),
            model,
            wire: layer.wire.unwrap_or_default(),
            api_key_command: layer.api_key_command.take(),
            max_tokens,
            cache_ttl: layer.cache_ttl,
            prompt_cache: layer.prompt_cache.take(),
            reasoning_effort: layer.reasoning_effort,
            reasoning_efforts: layer.reasoning_efforts.take(),
            cost: layer.cost,
            context_tokens,
            compact_threshold: layer.compact_threshold.or(room),
            command_output_bytes: need(layer.command_output_bytes, "command_output_bytes")?,
            media: layer.media.take().unwrap_or_default(),
            mcp: layer.mcp.take().unwrap_or_default(),
            agents: layer.agents.take().unwrap_or_default(),
            max_running_agents: need(layer.max_running_agents, "max_running_agents")?,
            extra_body: layer.extra_body.take(),
            shell: shell(layer.shell.take())?,
        })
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
    pub fn effective_cache_ttl(&self) -> Option<CacheTtl> {
        (self.wire == Wire::AnthropicMessages).then(|| self.cache_ttl.unwrap_or_default())
    }
    /// The lifetime of the recorded frame's prompt cache. Explicit metadata
    /// applies only to the profile's model and never fills an omitted tier.
    /// Built-in defaults use the recorded endpoint, wire, and TTL, so editing
    /// this profile cannot reinterpret an earlier frame's cache parameters.
    pub fn prompt_cache_lifetime(&self, frame: &lh_core::record::Frame) -> Option<u32> {
        let long = frame.cache_ttl == Some(CacheTtl::OneHour);
        if let Some(cache) = self.prompt_cache {
            if frame.model != self.configured_model {
                return None;
            }
            return (if long { cache.long } else { cache.short }).map(|n| n.0);
        }
        let url = Url::endpoint(&frame.endpoint).ok()?;
        (frame.wire == Wire::AnthropicMessages
            && url.scheme == "https"
            && url.host == "api.anthropic.com"
            && url.port == 443)
            .then_some(if long { 3600 } else { 300 })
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
        if !self.prompt_cache.is_none_or(|cache| {
            cache.short.is_none_or(Int::valid) && cache.long.is_none_or(Int::valid)
        }) {
            return invalid("prompt_cache");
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
pub fn invalid_effort(offered: &[Effort]) -> Error {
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
    source: Arc<str>,
    /// The files `source` included, and where each was: a snapshot keeps
    /// them, so editing one never changes a session past.
    includes: Vec<(PathBuf, Arc<str>)>,
    pub name: String,
    /// The profiles lh offers: all but the hidden ones, and the current one.
    pub profiles: Vec<String>,
    pub profile: Profile,
    /// The effort chosen over the profile's, if any: `/effort`, `--effort`,
    /// or a session's settings. [`Config::reasoning_effort`] is the one sent.
    pub effort: Option<Effort>,
    pub file: File,
    pub ui: UiSettings,
    pub prompts: Prompts,
    /// The configuration file, which an error names.
    pub path: PathBuf,
    /// `--auto`: every call is allowed without consulting `policy`. A
    /// process flag, never a field of the configuration file, and it follows
    /// this process's turns, including the children they start.
    pub auto: bool,
}
impl Config {
    /// The documents the host read for the file at `path`, what it includes
    /// first and the file itself last, merged with `profile` or else the one
    /// the file picks. `prompts` gives the prompts the shared settings name,
    /// which only the host can read. An error does not name the file.
    pub fn parse(
        path: &Path,
        documents: &[Document],
        profile: Option<&str>,
        prompts: impl FnOnce(&File) -> Result<Prompts>,
    ) -> Result<Self> {
        let (root, included) = documents.split_last().ok_or(Error::new("InvalidConfig"))?;
        if root.source.len() > LIMIT {
            return Err(Error::new("InputLimit"));
        }
        let mut file = fold(documents);
        let mut profiles = file.profiles.take().unwrap_or_default();
        file.keys = Some(keys_over_builtin(file.keys.take()));
        let name = select(&profiles, file.default.as_deref(), profile)?;
        let names = shown(&profiles, &name);
        acyclic(&profiles, &file)?;
        let selected = profiles
            .remove(&name)
            .ok_or_else(|| unknown_profile(&profiles))?;
        if let Some(field) = FILE_ONLY.into_iter().find(|field| selected.sets(field)) {
            return Err(Error::new("InvalidConfig").field(field));
        }
        profile_only(&file)?;
        let mut merged = selected.over(file).over(builtin());
        let file = File::take(&mut merged)?;
        let ui = UiSettings::take(&mut merged)?;
        let profile = Profile::take(&mut merged)?;
        let prompts = prompts(&file)?;
        prompts.check()?;
        let config = Self {
            source: root.source.as_str().into(),
            includes: (included.iter())
                .map(|document| (document.path.clone(), document.source.as_str().into()))
                .collect(),
            profile,
            profiles: names,
            prompts,
            name,
            effort: None,
            auto: false,
            file,
            ui,
            path: path.to_owned(),
        };
        config.validate()?;
        Ok(config)
    }

    /// The file's own text, as the host read it.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// The files the file included, and the text of each, in the order they
    /// applied.
    pub fn includes(&self) -> &[(PathBuf, Arc<str>)] {
        &self.includes
    }

    /// The names of the profiles the documents give.
    pub fn names(documents: &[Document]) -> Vec<String> {
        fold(documents)
            .profiles
            .unwrap_or_default()
            .into_keys()
            .collect()
    }

    /// The profiles the documents give that lh offers; `current` is always
    /// offered.
    pub fn shown(documents: &[Document], current: &str) -> Vec<String> {
        shown(&fold(documents).profiles.unwrap_or_default(), current)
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
        let bad_key = |key: &String| key.is_empty() || key.len() > 64 || profile.wire.reserved(key);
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
/// Every name in a profile's `agents`, its own or the file's, is a profile,
/// and no profile can start itself through them, however deep: so a tree of
/// children is never deeper than the profiles.
fn acyclic(profiles: &BTreeMap<String, Layer>, file: &Layer) -> Result<()> {
    let agents = |name: &str| {
        let profile = profiles.get(name).and_then(|layer| layer.agents.as_ref());
        profile
            .or(file.agents.as_ref())
            .map_or(&[][..], Vec::as_slice)
    };
    for name in profiles.keys() {
        if let Some(unknown) = agents(name).iter().find(|a| !profiles.contains_key(*a)) {
            let error = Error::new("UnknownProfile").with(Fact::Detail("profile", unknown.into()));
            return Err(error.field("agents"));
        }
    }
    // A shallow config may describe a deep graph. Keep its DFS on the heap,
    // and visit each edge once without rescanning the completed names or path.
    enum Visit {
        Active(usize),
        Done,
    }
    let mut visited = BTreeMap::new();
    let mut stack = Vec::new();
    for name in profiles.keys().map(String::as_str) {
        if visited.contains_key(name) {
            continue;
        }
        visited.insert(name, Visit::Active(0));
        stack.push((name, agents(name).iter()));
        while let Some((name, children)) = stack.last_mut() {
            let Some(child) = children.next() else {
                visited.insert(*name, Visit::Done);
                stack.pop();
                continue;
            };
            let child = child.as_str();
            match visited.get(child) {
                Some(Visit::Done) => {}
                Some(Visit::Active(at)) => {
                    let cycle = stack[*at..].iter().map(|(name, _)| *name).chain([child]);
                    let cycle = cycle.collect::<Vec<_>>().join(" -> ");
                    let error = Error::new("AgentCycle").with(Fact::Detail("profiles", cycle));
                    return Err(error.field("agents"));
                }
                None => {
                    visited.insert(child, Visit::Active(stack.len()));
                    stack.push((child, agents(child).iter()));
                }
            }
        }
    }
    Ok(())
}
/// The names of `profiles` lh offers, `current` always.
fn shown(profiles: &BTreeMap<String, Layer>, current: &str) -> Vec<String> {
    (profiles.iter())
        .filter(|(name, profile)| name.as_str() == current || profile.hidden != Some(true))
        .map(|(name, _)| name.clone())
        .collect()
}
fn loopback(url: &Url) -> bool {
    matches!(url.host.as_str(), "127.0.0.1" | "[::1]" | "localhost")
}
/// The profile named by `--profile`, else the file default, else the only
/// profile that is not hidden. Several leave the choice to the user.
fn select(
    profiles: &BTreeMap<String, Layer>,
    default: Option<&str>,
    requested: Option<&str>,
) -> Result<String> {
    if profiles.keys().any(|name| !text::valid_label(name)) {
        return Err(Error::new("InvalidProfile"));
    }
    if let Some(name) = requested.or(default) {
        if !text::valid_label(name) {
            return Err(Error::new("InvalidProfile"));
        }
        return match profiles.contains_key(name) {
            true => Ok(name.to_owned()),
            false => Err(unknown_profile(profiles)),
        };
    }
    let mut offered = (profiles.iter()).filter(|(_, profile)| profile.hidden != Some(true));
    match (offered.next(), offered.next(), profiles.len()) {
        (Some((name, _)), None, _) => Ok(name.clone()),
        (None, _, 1) => Ok(profiles.keys().next().expect("one profile").clone()),
        _ => Err(listed(Error::new("MissingProfile"), profiles)),
    }
}
/// A profile the file does not have, naming the ones it does.
fn unknown_profile(profiles: &BTreeMap<String, Layer>) -> Error {
    listed(Error::new("UnknownProfile"), profiles)
}
/// `error` with the names of `profiles`, when there are any.
fn listed(error: Error, profiles: &BTreeMap<String, Layer>) -> Error {
    let names = profiles.keys().cloned().collect::<Vec<_>>().join(", ");
    match names.is_empty() {
        true => error,
        false => error.with(Fact::Detail("profiles", names)),
    }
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
pub fn frame_with_tools(cfg: &Config, used_mcp: bool, used_agent: bool) -> Frame {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_agent_graph_uses_heap_and_reports_the_exact_cycle() {
        // Each YAML profile needs less than 40 bytes: this graph fits the
        // unchanged file limit without deep YAML nesting.
        const COUNT: usize = 16_384;
        let name = |at| format!("p{at:05}");
        let mut profiles: BTreeMap<_, _> = (0..COUNT)
            .map(|at| {
                let agents = (at + 1 < COUNT).then(|| vec![name(at + 1)]);
                (
                    name(at),
                    Layer {
                        agents,
                        ..Layer::default()
                    },
                )
            })
            .collect();
        let source_bytes = profiles
            .iter()
            .map(|(name, profile)| {
                let child = profile
                    .agents
                    .as_ref()
                    .map_or("", |agents| agents[0].as_str());
                format!("  {name}: {{agents: [{child}]}}\n").len()
            })
            .sum::<usize>();
        assert!(source_bytes + 128 < LIMIT);
        assert!(acyclic(&profiles, &Layer::default()).is_ok());
        profiles.get_mut(&name(COUNT - 1)).unwrap().agents = Some(vec![name(COUNT - 3)]);
        let error = acyclic(&profiles, &Layer::default()).unwrap_err();
        assert_eq!(error.name(), "AgentCycle");
        assert!(error.facts().iter().any(|fact| matches!(
            fact,
            Fact::Detail("profiles", cycle)
                if cycle == "p16381 -> p16382 -> p16383 -> p16381"
        )));
    }

    #[test]
    fn shared_agent_graph_keeps_inheritance_and_unknown_target_precedence() {
        let layer = |agents: Option<&[&str]>| Layer {
            agents: agents.map(|names| names.iter().map(|name| (*name).to_owned()).collect()),
            ..Layer::default()
        };
        let mut profiles = BTreeMap::from([
            ("a".into(), layer(Some(&["b", "c"]))),
            ("b".into(), layer(None)),
            ("c".into(), layer(Some(&["d"]))),
            ("d".into(), layer(Some(&[]))),
        ]);
        let file = layer(Some(&["d"]));
        assert!(acyclic(&profiles, &file).is_ok());
        profiles.get_mut("b").unwrap().agents = Some(vec!["a".into()]);
        profiles.get_mut("d").unwrap().agents = Some(vec!["missing".into()]);
        let error = acyclic(&profiles, &file).unwrap_err();
        assert_eq!(error.name(), "UnknownProfile");
        assert!(error.facts().iter().any(|fact| matches!(
            fact, Fact::Detail("profile", name) if name == "missing"
        )));
    }
}
