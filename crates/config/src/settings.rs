//! Consumer-facing resolved settings; no inheritance, merging, or host I/O.
use crate::{
    layer::{McpEntry, McpServer, MeterSpec, ServerName, ShellSpec, ToolDescriptions},
    prompts::Prompts,
    tree::Tree,
};
use lh_core::tool::Builtin;
use lh_core::{
    argv::InputMode,
    conversation::Message,
    record::{AGENT_DESCRIPTIONS_BYTES_LIMIT, AGENT_DESCRIPTIONS_LIMIT, Frame},
};
use lh_core::{
    error::{Error, Fact, Result},
    json::{self, Int},
    media::Kind,
    model::{CacheTtl, Dialect, Effort, Wire},
    policy::Policy,
    text,
    url::{Scheme, Url},
    usage::{Billing, Cost},
};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// Bytes of a configuration file.
pub const LIMIT: usize = 1024 * 1024;
/// The longest a provider may show no progress on a live connection, in
/// seconds: since it last read the prompt, reasoned, wrote or named a call,
/// or since the request's start before any of that. Dead paths, dropped
/// sends, and machine sleep fail much sooner via TCP keepalive, unacked-send
/// limits, and sleep detection; this bound only governs a peer that keeps
/// TCP alive while prefilling, thinking, or buffering tool calls. Keepalives
/// are no progress, and no sign of a fault either: a server sends them while
/// its model thinks, so a reply that gets them is given no less time than
/// one that gets nothing.
pub const IDLE_TIMEOUT_S: u32 = 300;
/// The longest a provider may take to finish an event once its first bytes
/// have arrived, in seconds.
pub const STALL_S: u32 = 60;
/// The `mcp` tool's call limit when neither the call nor the server names
/// one, in seconds.
pub const MCP_TIMEOUT_S: u32 = 60;
/// Deadline for running `api_key_command` before failing a provider request,
/// in seconds.
pub const API_KEY_TIMEOUT_S: u32 = 60;
/// How long the key an `api_key_command` printed is used before the command
/// runs again, unless the provider refuses it first, in seconds.
pub const API_KEY_HOLD_S: u32 = 3600;
/// Longest `api_key_command` allowed, in bytes.
pub const API_KEY_COMMAND_LIMIT: usize = 4096;
/// Tokens kept free at compaction when `compact_reserve` is unset.
pub const COMPACT_RESERVE_DEFAULT: u32 = 32000;
/// Agents of one session's whole tree allowed to run at once when unset.
pub const MAX_RUNNING_AGENTS_DEFAULT: u32 = 32;
/// Maximum value of `max_running_agents`.
pub const MAX_RUNNING_AGENTS_LIMIT: u32 = 1024;
/// Elapsed retry budget when `retry_budget_s` is unset, in seconds.
pub const RETRY_BUDGET_S_DEFAULT: u32 = 300;
/// Maximum value of `retry_budget_s`, in seconds.
pub const RETRY_BUDGET_S_LIMIT: u32 = 1800;
/// Longest `model.id` allowed, in bytes.
pub const MODEL_ID_LIMIT: usize = 256;
/// Longest encoded `extra_body` allowed, in bytes.
pub const EXTRA_BODY_LIMIT: usize = 4096;
/// The selected profile, including its resolved model, provider and host paths.
#[derive(Clone, PartialEq)]
pub struct Profile {
    pub endpoint: String,
    pub id: String,
    /// The profile's model id, used to match configured cost rates.
    pub(crate) configured_model: String,
    pub wire: Wire,
    pub dialect: Dialect,
    pub api_key_command: Option<String>,
    /// Static HTTP headers sent with every request to the provider.
    pub headers: BTreeMap<String, String>,
    pub max_tokens: Option<Int<1, { u32::MAX }>>,
    pub cache_ttl: Option<CacheTtl>,
    pub effort: Option<Effort>,
    pub efforts: Option<Vec<Effort>>,
    pub cost: Option<Cost>,
    /// How the provider charges for this model: a plan has no dollars at all,
    /// and no estimate is made for one.
    pub billing: Billing,
    pub context_tokens: Option<Int<1, 1_000_000_000>>,
    pub compact_threshold: Option<Int<1, 1_000_000_000>>,
    pub compact_reserve: Int<1, 1_000_000_000>,
    pub compaction: lh_core::compaction::Policy,
    pub media: Vec<Kind>,
    pub mcp: Vec<McpEntry>,
    pub description: Option<String>,
    pub agents: Vec<String>,
    /// The `agents` names that shadow another profile: the name this profile
    /// starts, and the profile that runs. A name absent here runs the profile
    /// of its own name.
    pub agent_targets: BTreeMap<String, String>,
    /// One-line descriptions of profiles this profile may start, by name.
    pub agent_descriptions: BTreeMap<String, String>,
    /// The model each agent this profile starts runs on, by visible name, as a
    /// canonical model id. An agent absent here runs on the model its own profile names.
    pub agent_models: BTreeMap<String, String>,
    /// The efforts each agent this profile starts prefers, in order, by
    /// visible name: the first its model offers wins, ahead of the child's
    /// profile `effort`. An agent absent here runs on its profile's.
    pub agent_efforts: BTreeMap<String, Vec<Effort>>,
    pub max_running_agents: Int<1, MAX_RUNNING_AGENTS_LIMIT>,
    pub extra_body: Option<Map<String, Value>>,
    /// The shells in the order written, each a tool of its name.
    pub shells: Vec<ShellSpec>,
    /// Opt-in per-tool-result status footer (off by default).
    pub meter: Option<MeterSpec>,
    /// Where the provider says how much of a subscription's rate window is
    /// used; unset says nothing on the border.
    pub limits: Option<lh_core::limits::Spec>,
    /// Each prompt's files; unset, the built-in prompt.
    pub rules: Option<Vec<PathBuf>>,
    pub compact: Option<Vec<PathBuf>>,
    pub tool_descriptions: ToolDescriptions,
    pub mcp_servers: BTreeMap<ServerName, McpServer>,
    pub absent_servers: Vec<String>,
    /// File-valued paths and the foreign directories confining them.
    pub confined: Vec<(PathBuf, PathBuf)>,
    /// The directories `read` reads as `NAME/PATH`, each name 1 to 64 of
    /// A-Z a-z 0-9 _ -.
    pub mounts: BTreeMap<String, crate::layer::Mount>,
    pub policy: Policy,
    pub ca_file: Option<PathBuf>,
    pub allow_http: bool,
    pub proxy_env: bool,
    pub retry_budget_s: Int<0, RETRY_BUDGET_S_LIMIT>,
    /// `hidden: true`: left out of the listing, while its name and an
    /// `agents` entry still reach it.
    pub hidden: bool,
}

/// CA and proxy settings for authentication, before a model is usable.
pub fn authentication(
    tree: &Tree,
    confined: impl FnOnce(&[(PathBuf, PathBuf)]) -> Result<()>,
) -> Result<(Option<PathBuf>, bool)> {
    crate::read::authentication(tree, confined)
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
    /// How long the provider keeps a prompt: Claude is asked for an hour
    /// where the record says nothing, and of another provider only the
    /// record knows.
    pub(crate) fn effective_cache_ttl(&self) -> Option<CacheTtl> {
        match self.wire {
            Wire::AnthropicMessages => Some(self.cache_ttl.unwrap_or_default()),
            _ => self.cache_ttl,
        }
    }
    /// Fields the wire needs or refuses: Claude needs `max_tokens` and takes
    /// no `none` or `minimal` effort.
    fn validate_wire(&self) -> Result<()> {
        if !self.dialect.valid_for(self.wire) {
            return Err(Error::new("InvalidConfig").field("dialect"));
        }
        let claude = self.wire == Wire::AnthropicMessages;
        if claude && self.max_tokens.is_none() {
            return Err(Error::new("InvalidConfig").field("max_tokens"));
        }
        let offered = |effort: &Effort| self.wire.efforts().contains(effort);
        if !self.effort.iter().all(offered) {
            return Err(Error::new("InvalidConfig").field("effort"));
        }
        if !self.efforts.iter().flatten().all(offered) {
            return Err(Error::new("InvalidConfig").field("efforts"));
        }

        Ok(())
    }
    /// The model's name, the effort allowlist, and the rates; a failure
    /// names its field.
    fn validate(&self) -> Result<()> {
        let efforts = self.efforts.as_deref();
        let invalid = |field| Err(Error::new("InvalidConfig").field(field));
        if !text::valid(&self.id, MODEL_ID_LIMIT) {
            return invalid("id");
        }
        // The default config's ChatGPT profile ships without a model: one
        // the provider would refuse is refused here, before any request.
        if self.id == "MODEL" {
            let fix = "set id to the provider's model id".into();
            return Err(Error::new("InvalidConfig")
                .field("id")
                .with(Fact::Detail("fix", fix)));
        }
        // A reply as long as the window leaves no room for the prompt.
        if let (Some(max), Some(window)) = (self.max_tokens, self.context_tokens)
            && max.get() >= window.get()
        {
            return invalid("max_tokens");
        }
        if !efforts.is_none_or(|efforts| valid_efforts(efforts, self.effort)) {
            return invalid("efforts");
        }
        if !self.cost.is_none_or(|cost| cost.valid()) {
            return invalid("cost");
        }
        if let Some(description) = &self.description
            && !text::valid_description(description)
        {
            return invalid("description");
        }
        let desc_bytes: usize = self
            .agent_descriptions
            .iter()
            .map(|(name, desc)| name.len() + desc.len())
            .sum();
        if self.agent_descriptions.len() > AGENT_DESCRIPTIONS_LIMIT
            || desc_bytes > AGENT_DESCRIPTIONS_BYTES_LIMIT
            || !self
                .agent_descriptions
                .iter()
                .all(|(name, desc)| text::valid_label(name) && text::valid_description(desc))
        {
            return invalid("agents");
        }
        Ok(())
    }
    /// One credential source; plain HTTP only to a loopback host, unless
    /// allowed.
    fn validate_auth(&self) -> Result<()> {
        let url = Url::endpoint(&self.endpoint).map_err(|e| e.field("endpoint"))?;
        if url.scheme() == Scheme::Http && !self.allow_http && !loopback(&url) {
            return Err(Error::new("InvalidTransport").field("endpoint"));
        }
        let command = self.api_key_command.as_deref();
        if !command.is_none_or(|command| text::valid(command, API_KEY_COMMAND_LIMIT)) {
            return Err(Error::new("InvalidCredentialSource").field("api_key_command"));
        }
        crate::layer::provider_headers(&self.headers).map_err(|e| e.field("headers"))?;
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
    /// The effort chosen over the profile's default, saved in session settings.
    /// [`Config::effort`] is the one sent.
    pub effort: Option<Effort>,
    pub prompts: Prompts,
    /// The configuration file, which an error names.
    pub path: PathBuf,
    /// `--auto`: what a layer would ask about is allowed while its `deny`
    /// rules stay enforced. It is the session tree's, fixed at its birth and
    /// kept by its log, so a resume or a fork keeps it. Never a field of the
    /// configuration file.
    pub auto: bool,
    /// The canonical id of the model this load runs on: the one a passed name
    /// names, else the profile's own or the default's. `None` for a model
    /// written in place, which has no id. A session compares ids, not names.
    pub model_id: Option<String>,
    /// The model's own key in the configuration, for display: the last part
    /// of the canonical id, such as `qwen4_35b_a3b`. `None` for an inline
    /// model, where the provider id is all there is to show.
    pub model_name: Option<String>,
}
impl Config {
    /// Read the selected profile and its reachable agents from the closed tree.
    /// The host supplies prompt reading; no command runs here.
    pub fn parse(
        path: &Path,
        tree: &Tree,
        profile: Option<&str>,
        model: Option<&str>,
        prompts: impl FnMut(&Profile) -> Result<Prompts>,
    ) -> Result<Self> {
        crate::read::parse(path, tree, profile, model, prompts)
    }

    /// The canonical id of the model `name` names in the root of `tree`, as a
    /// client writes it: `models/NAME` or `NAME`. A name the root does not
    /// hold comes back as written. Pure: it reads only the tree it is given.
    pub fn canonical_model_id(tree: &Tree, name: &str) -> Result<String> {
        crate::read::root_id(tree, name)
    }

    /// The names of the models the root `models` map holds, in written order:
    /// the names `--model` accepts. Pure: it reads only the tree it is given.
    pub fn model_names(tree: &Tree) -> Result<Vec<String>> {
        crate::read::model_names(tree)
    }

    /// Listed profile short names, in written order: those that do not say
    /// `hidden: true`.
    pub fn names(tree: &Tree) -> Result<Vec<String>> {
        Ok(crate::read::listed(tree)?
            .into_iter()
            .map(|(name, _)| name)
            .collect())
    }

    /// The listed names as a person is offered them: the profile taken
    /// when none is named comes first, if the file has such a one.
    pub fn offered(tree: &Tree) -> Result<Vec<String>> {
        let mut names = Self::names(tree)?;
        let default = crate::read::select(tree, None).ok().map(|(name, _)| name);

        if let Some(at) = default.and_then(|default| names.iter().position(|name| *name == default))
        {
            names[..=at].rotate_right(1);
        }

        Ok(names)
    }

    pub fn validate(&self) -> Result<()> {
        let profile = &self.profile;
        profile.validate()?;
        profile.validate_auth()?;
        profile.validate_wire()?;
        let media = &profile.media;
        if (media.iter().enumerate()).any(|(index, kind)| media[..index].contains(kind)) {
            return Err(Error::new("InvalidConfig").field("media"));
        }
        let (servers, mcp) = (&profile.mcp_servers, &profile.mcp);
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
            && (json::encode(extra, EXTRA_BODY_LIMIT).is_err() || extra.keys().any(bad_key))
        {
            return Err(Error::new("InvalidExtraBody").field("extra_body"));
        }
        Ok(())
    }

    /// Effort values this profile offers: its allowlist, else all its wire
    /// takes.
    pub fn efforts(&self) -> &[Effort] {
        self.profile
            .efforts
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
    pub fn effort(&self) -> Option<Effort> {
        self.effort.or(self.profile.effort)
    }
}
fn loopback(url: &Url) -> bool {
    matches!(url.host(), "127.0.0.1" | "[::1]" | "localhost")
}
/// The portable provider frame. Previously used MCP and agent tools stay
/// declared even when a profile no longer offers new calls to them.
pub fn frame(cfg: &Config, messages: &[Message]) -> Frame {
    frame_with_tools(
        cfg,
        lh_core::conversation::used(messages, Builtin::Mcp),
        lh_core::conversation::used(messages, Builtin::Agent),
    )
}
/// `text`, a tool's description, with what `read` names after it, as
/// `shell_schema` carries it: the schemas of `mcp` and of `agent` say nothing
/// of the mounts, and a profile with no shell has no other tool to say them.
fn with_mounts(text: &str, mounted: &str) -> String {
    match mounted.trim_end() {
        "" => text.trim_end().to_owned(),
        mounted => format!("{}\n\n{mounted}", text.trim_end()),
    }
}
/// Build the same frame from authoritative tool-usage facts without copying the
/// conversation into a view. Edits reset those facts in the sole History.
pub(crate) fn frame_with_tools(cfg: &Config, used_mcp: bool, used_agent: bool) -> Frame {
    let profile = &cfg.profile;
    // What `read` names is said once, by the first tool that reads it: the
    // first shell, else `mcp`, else `agent`. Without a shell, neither `/` nor
    // skills can be bare-read, so only the mount names are advertised.
    let mut mounted = if profile.shells.is_empty() {
        crate::prompts::mounts_only(&cfg.prompts.mounts).to_owned()
    } else {
        crate::prompts::readable(&cfg.prompts.mounts)
    };
    let mut tools = Vec::new();

    for shell in &profile.shells {
        let default_text = match shell.input {
            InputMode::Arg => crate::prompts::SHELL,
            InputMode::Stdin => crate::prompts::SHELL_STDIN,
        };
        let text = cfg.prompts.shells.get(&shell.name);
        let text = text.map_or(default_text, String::as_str);
        let schema = lh_core::conversation::shell_schema;
        let shell_mounted = std::mem::take(&mut mounted);
        let tool = schema(
            &shell.name,
            text,
            shell.timeout_s.get().into(),
            shell.max_timeout_s.get().into(),
            &profile.media,
            &shell_mounted,
            shell.input,
        );
        tools.push(tool);
    }

    if !profile.mcp.is_empty() || used_mcp {
        let mcp = lh_core::conversation::mcp_schema;

        let text = with_mounts(&cfg.prompts.mcp, &std::mem::take(&mut mounted));
        tools.push(mcp(&text, MCP_TIMEOUT_S));
    }
    if !profile.agents.is_empty() || used_agent {
        let agent = lh_core::conversation::agent_schema;
        let load_shell = profile.shells.first().map(|shell| shell.name.as_str());

        let text = with_mounts(&cfg.prompts.agent, &std::mem::take(&mut mounted));
        tools.push(agent(&text, profile.max_running_agents.get(), load_shell));
    }
    Frame {
        endpoint: profile.endpoint.clone(),
        wire: profile.wire,
        dialect: profile.dialect,
        model: profile.id.clone(),
        max_tokens: profile.max_tokens.map(Int::get),
        instructions: cfg.prompts.instructions.clone(),

        tools,
        extra_body: profile.extra_body.clone(),
        cache_ttl: profile.effective_cache_ttl(),
    }
}
