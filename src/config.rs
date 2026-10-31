//! One configuration file: shared settings plus named profiles, over the
//! default built into lh. Exactly one profile is selected per invocation.
use crate::{
    error::{Error, Fact, PathLabel, Result},
    executor::{Argv, Variables},
    file::{self, absolute, read, resolve},
    media::Kind,
    policy::Policy,
    wire::{CacheTtl, Effort, Native, Wire},
    yaml,
};
use lh_core::{color::Colors, warming};
use lh_core::{
    command::Aliases,
    conversation::{PROMPT_LIMIT, server_named, tool_named},
    json::{self, Int},
    keys::Bindings,
    text,
    url::Url,
    usage::Cost,
};
use lh_fields::Fields;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Bytes of a configuration file.
const LIMIT: usize = 1024 * 1024;
/// Further attempts per model call; retries and continuations after a broken
/// stream share them, and the waits double from 0.5s to 8s.
pub const RETRY_MAX: u32 = 4;
/// The longest silence allowed while waiting for a response or its next
/// chunk, in seconds.
pub const IDLE_TIMEOUT_S: u32 = 120;
/// Settings lh no longer reads. A file that still sets one is refused at its
/// line, and never rewritten; a session's recorded file drops them.
const REMOVED: [&str; 3] = ["command_descriptions", "retry_max", "idle_timeout_s"];
/// The configuration built in: every field a file leaves out comes from it,
/// and `lh init` writes it.
pub const DEFAULT: &str = include_str!("config.yaml");
/// The prose of the manual `lh config help` prints, with `{{fields}}` where
/// the field reference goes: that part is built from the fields themselves.
pub const MANUAL: &str = include_str!("config.md");
/// The built-in prompts, each of which a field may replace: unset, the one
/// built in applies, so a new version's prompts reach every config that
/// left them alone.
pub const INSTRUCTIONS: &str = include_str!("prompts/instructions.md");
pub const COMPACT: &str = include_str!("prompts/compact.md");
pub const RESUME: &str = include_str!("prompts/resume.md");
pub const SHELL: &str = include_str!("prompts/shell.md");
pub const MCP: &str = include_str!("prompts/mcp.md");
pub const AGENT: &str = include_str!("prompts/agent.md");

/// One layer of settings as a file writes it: the built-in default, the file,
/// or one of its profiles. Each field it sets replaces the whole field of the
/// layer under it; `over` stacks them. Every field is optional, so a layer
/// names only what it sets, and each field's doc comment is its row in
/// `lh config help`, with what its type takes.
#[derive(Clone, Default, Deserialize, Fields)]
#[serde(deny_unknown_fields)]
pub struct Layer {
    /// The profile used when no `--profile` is given; required once more than
    /// one is offered. The file's own.
    pub default: Option<String>,
    /// Each profile is a provider and a model, and may set any field the
    /// reference marks both or profile, never one it marks file. The file's
    /// own; a profile holds no profiles.
    pub profiles: Option<BTreeMap<String, Layer>>,
    /// Files applied beneath this one, later over earlier, each path relative
    /// to the file that names it. One level: an included file cannot include.
    /// A setting an included file makes can be overridden, never removed.
    pub include: Option<Vec<PathBuf>>,
    /// Keep prompt caches warm when worthwhile: `streaming` during a turn,
    /// `idle` also between turns, or `off`. Default `streaming`; requests cost
    /// money. The file's own; see Cache warming below.
    pub cache_warming: Option<warming::Mode>,
    /// Left out of what lh lists and picks on its own; naming it still works.
    pub hidden: Option<bool>,
    /// A URL: where requests go, required. Plain http is refused to any host
    /// but a loopback one unless `allow_http`, as is anything a URL would have
    /// to escape.
    pub endpoint: Option<String>,
    /// The model's id at the provider; required, 1 to 256 bytes.
    pub model: Option<String>,
    /// The request and reply format; default `chat_completions`.
    pub wire: Option<Wire>,
    /// A shell command that prints the key, at most 4096 bytes. It runs once
    /// per turn, in the config's directory, outside the launcher. Left out
    /// for a server that wants no key.
    pub api_key_command: Option<String>,
    /// Output cap; required on `anthropic_messages`. The provider is the
    /// authority on its own smaller ceiling, and names it in a 400.
    pub max_tokens: Option<Int<1, { u32::MAX }>>,
    /// How long Claude keeps the cached prompt; default `1h`. Only on
    /// `anthropic_messages`, and refused on any other wire.
    pub cache_ttl: Option<CacheTtl>,
    /// Known prompt-cache lifetimes in seconds, not request parameters. An
    /// omitted tier is unknown; see Cache warming below.
    pub prompt_cache: Option<PromptCache>,
    /// The effort sent to the provider; `default` leaves the parameter out.
    /// Claude takes no `none` or `minimal`.
    pub reasoning_effort: Option<Effort>,
    /// The efforts this model accepts, in picker order: at most eight, no
    /// repeats, and it must hold `reasoning_effort`. Unset offers every effort
    /// the wire takes; `[]` offers none.
    pub reasoning_efforts: Option<Vec<Effort>>,
    /// Fields merged into each request body, at most 4096 bytes of JSON. A key
    /// that names a field the wire owns is refused.
    pub extra_body: Option<Map<String, Value>>,
    /// USD per million tokens, for the price a turn shows. Without the rates
    /// there is no price, and it is never a bill; see Cost below.
    pub cost: Option<Cost>,
    /// The model's window. The source of the default `compact_threshold`,
    /// which the status line measures the last response's tokens against.
    pub context_tokens: Option<Int<1, 1_000_000_000>>,
    /// Compact mid-turn, after a batch, once the last response's tokens reach
    /// this.
    pub compact_threshold: Option<Int<1, 1_000_000_000>>,
    /// Bytes of each command's output the model reads, from its start and its
    /// end; default 32768. The output file keeps all of it.
    pub command_output_bytes: Option<Int<1024, 1_048_576>>,
    /// Types of file the model takes with `view`; no repeats. With any, the
    /// `shell` tool offers `view`.
    pub media: Option<Vec<Kind>>,
    /// The MCP tools the model may use. `SERVER` alone is every tool of it;
    /// `PATTERN` is a tool name or a start ending in `*`, and `*` alone is
    /// every tool.
    pub mcp: Option<Vec<McpEntry>>,
    /// The servers `mcp` may name, and how to start each. The file's own; see
    /// MCP servers below.
    pub mcp_servers: Option<BTreeMap<ServerName, McpServer>>,
    /// The profiles this one may start as children with the `agent` tool.
    pub agents: Option<Vec<String>>,
    /// Children that may run at once; default 4.
    pub max_running_agents: Option<Int<1, 64>>,
    /// The system message: these files, joined byte for byte, in place of the
    /// one built in. A model writes its own, so a file cannot set this.
    pub rules: Option<Vec<PathBuf>>,
    /// The compaction prompt, and the prompt after a mid-turn compaction.
    pub compact: Option<Vec<PathBuf>>,
    /// The prompt that resumes a conversation.
    pub resume: Option<Vec<PathBuf>>,
    /// Each tool's description, in place of the one built in; lh adds the
    /// facts it knows, such as limits.
    pub tool_descriptions: Option<ToolDescriptions>,
    /// Where Tab finds a `$name`: the first match under these entries gives a
    /// file's text, or what it prints if the file is executable.
    pub snippets: Option<Vec<PathBuf>>,
    /// For each tool, regexes that match a call's whole text and what each
    /// does; see Policy below. A profile's replaces the file's whole, and the
    /// file's replaces the default's, which allows every `agent` call.
    pub policy: Option<Policy>,
    /// The launcher a profile's commands run through: the program, then its
    /// arguments, with the command appended last. A session keeps the launcher
    /// it saved, which `/environment` edits.
    pub environment: Option<Argv>,
    /// Allow plain HTTP to any host, keys included; a loopback host needs no
    /// setting.
    pub allow_http: Option<bool>,
    /// CA roots to trust, in place of the system's.
    pub ca_file: Option<PathBuf>,
    /// Take `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, and `NO_PROXY` from the
    /// environment; off by default.
    pub proxy_env: Option<bool>,
    /// The default time limit for a shell call, in seconds; default 60.
    pub command_timeout_s: Option<Int<1, { lh_core::conversation::TIMEOUT_LIMIT }>>,
    /// Ring the bell and post a desktop notification: for an approval that
    /// waits, and for a turn that ends.
    pub notify: Option<bool>,
    /// Record additional local execution metadata for later analysis; nothing
    /// is uploaded.
    pub tracing: Option<bool>,
    /// The UI's four colors; see Colors below.
    pub colors: Option<Colors>,
    /// Each key's actions, in the order they are tried. The file's own; see
    /// Keys below.
    pub keys: Option<BTreeMap<String, Chain>>,
    /// Other names for the `/` commands. The file's own, so every profile
    /// reads the same words; see Slash commands below.
    pub commands: Option<BTreeMap<String, String>>,
}

/// What a field of this type takes, in the manual's words: the type says it,
/// so no field says it twice.
pub trait Accepts {
    fn accepts() -> String;
}
/// The types whose phrase is fixed: one literal each, in the order the manual
/// prints them.
macro_rules! takes {
    ($($type:ty => $words:literal),* $(,)?) => {$(
        impl Accepts for $type {
            fn accepts() -> String {
                $words.to_owned()
            }
        }
    )*};
}
takes! {
    bool => "true or false",
    String => "text",
    PathBuf => "PATH",
    Vec<Effort> => "[EFFORT...]",
    Vec<PathBuf> => "[PATH...]",
    Vec<String> => "[NAME...]",
    Vec<McpEntry> => "[SERVER or SERVER PATTERN...]",
    Map<String, Value> => "a map of JSON",
    BTreeMap<String, Layer> => "NAME to a profile",
    BTreeMap<String, Chain> => "KEY to actions",
    BTreeMap<String, String> => "ALIAS to COMMAND",
    BTreeMap<ServerName, McpServer> => "NAME to a server",
    Colors => "a [color block](#colors)",
    Cost => "a [cost block](#cost)",
    PromptCache => "a map of `short` and `long`, each 1 to 86400 seconds",
    Policy => "a map of `shell`, `mcp`, `agent` to [rules](#policy)",
    ToolDescriptions => "a map of `shell`, `mcp`, `agent` to FILE",
    Argv => "[PROGRAM, ARG...]",
}
/// An optional field takes what its type takes: left out is no value.
impl<T: Accepts> Accepts for Option<T> {
    fn accepts() -> String {
        T::accepts()
    }
}
/// A number's own bounds, which the type carries.
impl<const MIN: u32, const MAX: u32> Accepts for Int<MIN, MAX> {
    fn accepts() -> String {
        format!("{MIN} to {MAX}")
    }
}
/// A closed set names itself, so a rename reaches the manual.
impl Accepts for Wire {
    fn accepts() -> String {
        either(&spelled(&Wire::ALL))
    }
}
impl Accepts for Effort {
    fn accepts() -> String {
        either(&spelled(&Effort::ALL))
    }
}
impl Accepts for warming::Mode {
    fn accepts() -> String {
        either(&spelled(&warming::Mode::ALL))
    }
}
impl Accepts for CacheTtl {
    fn accepts() -> String {
        either(&spelled(&[CacheTtl::FiveMinutes, CacheTtl::OneHour]))
    }
}
impl Accepts for Vec<Kind> {
    fn accepts() -> String {
        format!("[{}]", either(&spelled(&crate::media::KINDS)))
    }
}
/// A closed set's names, in the order given, spelled as the file writes them:
/// the serde name each type already answers to.
fn spelled<T: Serialize>(all: &[T]) -> Vec<String> {
    (all.iter())
        .filter_map(|value| match serde_json::to_value(value) {
            Ok(Value::String(name)) => Some(name),
            _ => None,
        })
        .collect()
}
/// A choice as the manual lists it: `a or b`.
fn either(names: &[String]) -> String {
    (names.iter())
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(" or ")
}

/// One field as the manual prints it: its name, what its type takes, and its
/// doc comment.
pub struct Field {
    pub name: &'static str,
    /// What the type takes, which the derive reads off the field's type.
    pub accepts: fn() -> String,
    doc: &'static str,
}
impl Field {
    /// Its doc comments as one line, which the manual prints as its row, and a
    /// test holds to a table cell.
    fn doc(&self) -> &'static str {
        self.doc.trim()
    }
}

/// The field reference: one row per field, in the order the struct writes
/// them, so a field's doc comment is its row.
fn reference() -> String {
    let mut out =
        String::from("| Field | Takes | Set in | What it does |\n| --- | --- | --- | --- |\n");
    for field in Layer::FIELDS {
        out += &format!(
            "| `{}` | {} | {} | {} |\n",
            field.name,
            (field.accepts)(),
            scope(field.name),
            field.doc()
        );
    }
    out
}

/// The layer a field may be set in, as the reference says it.
fn scope(name: &str) -> &'static str {
    if FILE_ONLY.contains(&name) {
        "file"
    } else if PROFILE_ONLY.contains(&name) {
        "profile"
    } else {
        "both"
    }
}

/// The manual `lh config help` prints: the prose in `config.md`, with the field
/// reference built from the fields themselves at the line that says
/// `{{fields}}`.
pub fn manual() -> String {
    MANUAL.replace("{{fields}}", &reference())
}

/// The same manual as a page `man` prints: the prose with the macros it reads,
/// and the field reference as one tagged entry per field, since a page has no
/// room for a table.
pub fn man() -> String {
    let (before, after) = MANUAL
        .split_once("{{fields}}")
        .expect("the manual marks where the fields go");
    format!(
        "{}{}{}",
        crate::roff::prose(before),
        reference_man(),
        crate::roff::prose(after)
    )
}

/// The field reference as a page reads it: the field's name on its own line,
/// what its type takes and the layer that may set it under it, then its doc
/// comment, indented two columns in.
///
/// Two columns is one fewer than the shortest name, so a name never shares its
/// line with the phrase, and every entry reads the same.
fn reference_man() -> String {
    let mut out = String::new();
    for field in Layer::FIELDS {
        out += &format!(
            ".IP \"\\fB{}\\fP\" 2\n.I {} \\(en {}\n.br\n{}\n",
            crate::roff::text(field.name),
            crate::roff::inline(&(field.accepts)()),
            scope(field.name),
            crate::roff::inline(field.doc()),
        );
    }
    out
}

/// Fields only the file itself may set, never a profile.
const FILE_ONLY: [&str; 7] = [
    "default",
    "profiles",
    "include",
    "cache_warming",
    "mcp_servers",
    "keys",
    "commands",
];
/// Fields only a profile may set, never the file: `hidden` where a document is
/// read, the other two in the merge.
const PROFILE_ONLY: [&str; 3] = ["hidden", "rules", "environment"];
/// Refuse a file-level field only a profile may set: a file-level `rules`
/// would be a default no model wrote, and a file-level launcher a program no
/// profile named.
fn profile_only(file: &Layer) -> Result<()> {
    match PROFILE_ONLY.into_iter().find(|field| file.sets(field)) {
        Some(field) => Err(Error::new("InvalidConfig").field(field)),
        None => Ok(()),
    }
}
/// A key's actions: one name, or a list of them.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum Chain {
    One(String),
    Many(Vec<String>),
}
impl Chain {
    fn names(self) -> Vec<String> {
        match self {
            Self::One(name) => vec![name],
            Self::Many(names) => names,
        }
    }
}
/// The files that replace tools' own descriptions, each optional; lh adds
/// the facts it knows, such as limits.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDescriptions {
    pub shell: Option<PathBuf>,
    pub mcp: Option<PathBuf>,
    pub agent: Option<PathBuf>,
}

/// Known lifetimes of a provider's prompt cache, in seconds. Missing tiers
/// stay unknown, even when a built-in provider default would otherwise apply.
/// This metadata never becomes an outgoing request parameter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PromptCache {
    pub short: Option<Int<1, 86400>>,
    pub long: Option<Int<1, 86400>>,
}

/// Provider and model fields of the selected profile, merged.
#[derive(Clone)]
pub struct Profile {
    pub endpoint: String,
    pub model: String,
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
    pub command_output_bytes: Int<1024, 1_048_576>,
    pub media: Vec<Kind>,
    pub mcp: Vec<McpEntry>,
    pub agents: Vec<String>,
    pub max_running_agents: Int<1, 64>,
    pub extra_body: Option<Map<String, Value>>,
    pub environment: Argv,
}

/// The rest of the settings, merged: the file's, the profile's over them,
/// and the default's under both.
#[derive(Clone)]
pub struct File {
    pub default: Option<String>,
    pub cache_warming: warming::Mode,
    /// Each prompt's files; unset, the built-in prompt.
    pub rules: Option<Vec<PathBuf>>,
    pub compact: Option<Vec<PathBuf>>,
    pub resume: Option<Vec<PathBuf>>,
    pub tool_descriptions: ToolDescriptions,
    pub snippets: Vec<PathBuf>,
    pub mcp_servers: BTreeMap<ServerName, McpServer>,
    pub policy: Policy,
    pub ca_file: Option<PathBuf>,
    pub allow_http: bool,
    pub proxy_env: bool,
    pub command_timeout_s: Int<1, { lh_core::conversation::TIMEOUT_LIMIT }>,
    pub notify: bool,
    pub tracing: bool,
    /// Further attempts per model call: [`RETRY_MAX`], which no file sets. An
    /// offline evaluation sets 0 to bound what a failing provider costs.
    pub retry_max: u32,
    pub colors: Colors,
    pub keys: Bindings,
    /// The other names the `/` commands answer to.
    pub commands: Aliases,
}
/// A field the merged layers must set: the default sets all but the
/// endpoint and model.
fn need<T>(value: Option<T>, field: &'static str) -> Result<T> {
    value.ok_or_else(|| Error::new("InvalidConfig").field(field))
}
impl File {
    /// The settings of `layer`, merged, leaving its profile fields.
    fn take(layer: &mut Layer) -> Result<Self> {
        Ok(Self {
            default: layer.default.take(),
            cache_warming: need(layer.cache_warming, "cache_warming")?,
            rules: layer.rules.take(),
            compact: layer.compact.take(),
            resume: layer.resume.take(),
            tool_descriptions: layer.tool_descriptions.take().unwrap_or_default(),
            snippets: layer.snippets.take().unwrap_or_default(),
            mcp_servers: layer.mcp_servers.take().unwrap_or_default(),
            policy: layer.policy.take().unwrap_or_default(),
            ca_file: layer.ca_file.take(),
            allow_http: layer.allow_http.unwrap_or_default(),
            proxy_env: layer.proxy_env.unwrap_or_default(),
            command_timeout_s: need(layer.command_timeout_s, "command_timeout_s")?,
            notify: need(layer.notify, "notify")?,
            tracing: need(layer.tracing, "tracing")?,
            retry_max: RETRY_MAX,
            colors: layer.colors.take().unwrap_or_default(),
            keys: Bindings::parse(
                &(layer.keys.take().unwrap_or_default().into_iter())
                    .map(|(key, chain)| (key, chain.names()))
                    .collect(),
            )?,
            commands: Aliases::new(&layer.commands.take().unwrap_or_default())?,
        })
    }
}
/// An MCP server's name: 1 to 64 of A-Z a-z 0-9 _ -.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(try_from = "String")]
pub struct ServerName(String);
impl TryFrom<String> for ServerName {
    type Error = Error;
    fn try_from(name: String) -> Result<Self> {
        match server_named(&name) {
            true => Ok(Self(name)),
            false => Err(Error::new("InvalidServerName")),
        }
    }
}
impl std::ops::Deref for ServerName {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}
impl std::borrow::Borrow<str> for ServerName {
    fn borrow(&self) -> &str {
        &self.0
    }
}
/// How lh starts an MCP server over stdio. Which calls run is the policy's
/// to say.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServer {
    pub command: Argv,
    /// Variables the server gets even where commands would not: names only.
    #[serde(default)]
    pub env: Vec<EnvName>,
}
/// MCP tool names: a name, or a start ending in `*`; `*` alone is every
/// tool.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct ToolPattern(String);
impl TryFrom<String> for ToolPattern {
    type Error = Error;
    fn try_from(pattern: String) -> Result<Self> {
        match pattern.strip_suffix('*') {
            Some("") => Ok(Self(pattern)),
            Some(start) if tool_named(start) => Ok(Self(pattern)),
            None if tool_named(&pattern) => Ok(Self(pattern)),
            _ => Err(Error::new("InvalidToolPattern")),
        }
    }
}
impl ToolPattern {
    pub fn matches(&self, tool: &str) -> bool {
        match self.0.strip_suffix('*') {
            Some(start) => tool.starts_with(start),
            None => tool == self.0,
        }
    }
}
/// One entry of a profile's `mcp`: `SERVER`, every tool, or `SERVER PATTERN`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct McpEntry {
    pub server: ServerName,
    pub tools: ToolPattern,
}
impl TryFrom<String> for McpEntry {
    type Error = Error;
    fn try_from(entry: String) -> Result<Self> {
        let (server, tools) = entry.split_once(' ').unwrap_or((&entry, "*"));
        Ok(Self {
            server: server.to_owned().try_into()?,
            tools: tools.to_owned().try_into()?,
        })
    }
}
/// An environment variable's name: 1 to 128 of A-Z a-z 0-9 _, not starting
/// with a digit.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct EnvName(String);
impl TryFrom<String> for EnvName {
    type Error = Error;
    fn try_from(name: String) -> Result<Self> {
        let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        let first = name.bytes().next();
        match (1..=128).contains(&name.len())
            && first.is_some_and(|b| !b.is_ascii_digit())
            && name.bytes().all(plain)
        {
            true => Ok(Self(name)),
            false => Err(Error::new("InvalidEnvName")),
        }
    }
}
impl std::ops::Deref for EnvName {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl Profile {
    /// The provider and model fields of `layer`, merged.
    fn take(layer: &mut Layer) -> Result<Self> {
        let max_tokens = layer.max_tokens;
        let context_tokens = layer.context_tokens;
        // What the window leaves beside the reply, with a fifth to spare
        // for the turn that crosses it; `validate` refuses a reply that
        // fills the window.
        let room = context_tokens.map(|window| {
            let room = window.0.saturating_sub(max_tokens.map_or(0, |n| n.0));
            Int((room / 5 * 4).max(1))
        });
        Ok(Self {
            endpoint: need(layer.endpoint.take(), "endpoint")?,
            model: need(layer.model.take(), "model")?,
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
            environment: need(layer.environment.take(), "environment")?,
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
    /// Whether this profile shows `tool` of `server` to the model.
    pub fn shows(&self, server: &str, tool: &str) -> bool {
        (self.mcp.iter()).any(|entry| *entry.server == *server && entry.tools.matches(tool))
    }
    /// The cache TTL sent, on the wire that takes one.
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
            if frame.model != self.model {
                return None;
            }
            return (if long { cache.long } else { cache.short }).map(|n| n.0);
        }
        let url = endpoint_url(&frame.endpoint).ok()?;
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
        let url = endpoint_url(&self.endpoint).map_err(|e| e.field("endpoint"))?;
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
/// An effort refused, naming the ones `offered`.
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

/// The prompts, each from the files its field names, else built in.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prompts {
    /// The system message.
    pub instructions: String,
    pub compact: String,
    pub resume: String,
    /// The tools' own descriptions.
    pub shell: String,
    pub mcp: String,
    pub agent: String,
}
impl Prompts {
    fn read(file: &File) -> Result<Self> {
        let joined = |paths: &Option<Vec<PathBuf>>, field, built: &str| match paths {
            Some(paths) => prompt(paths, field),
            None => Ok(built.to_owned()),
        };
        let tools = &file.tool_descriptions;
        let tool = |path: &Option<PathBuf>, built: &str| match path {
            Some(path) => prompt(std::slice::from_ref(path), "tool_descriptions"),
            None => Ok(built.to_owned()),
        };
        let prompts = Self {
            instructions: joined(&file.rules, "rules", INSTRUCTIONS)?,
            compact: joined(&file.compact, "compact", COMPACT)?,
            resume: joined(&file.resume, "resume", RESUME)?,
            shell: tool(&tools.shell, SHELL)?,
            mcp: tool(&tools.mcp, MCP)?,
            agent: tool(&tools.agent, AGENT)?,
        };
        prompts.check()?;
        Ok(prompts)
    }
    fn check(&self) -> Result<()> {
        for (field, text) in [
            ("rules", &self.instructions),
            ("compact", &self.compact),
            ("resume", &self.resume),
            ("shell", &self.shell),
            ("mcp", &self.mcp),
            ("agent", &self.agent),
        ] {
            if text.len() > PROMPT_LIMIT || text.contains('\0') {
                return Err(Error::new("InvalidPrompt").field(field));
            }
        }
        // A compaction must ask for something, and say how to go on.
        for (field, text) in [("compact", &self.compact), ("resume", &self.resume)] {
            if text.trim().is_empty() {
                return Err(Error::new("InvalidPrompt").field(field));
            }
        }
        Ok(())
    }
}

/// A validated view's source and resolved prompts, not a second settings schema.
/// Re-merging uses the same parser without reopening mutable prompt/config files.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Snapshot {
    source: String,
    /// The files the configuration included, and where each was, in the
    /// order they applied.
    includes: Vec<Include>,
    prompts: Prompts,
}
/// One file a snapshot keeps: a config edit never changes a session past.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Include {
    path: PathBuf,
    source: String,
}
impl Snapshot {
    pub(crate) fn validate(&self) -> Result<()> {
        let long = |source: &str| source.len() > LIMIT;
        if long(&self.source) || (self.includes.iter()).any(|include| long(&include.source)) {
            return Err(Error::new("InputLimit"));
        }
        self.prompts.check()
    }
}
struct Restored {
    prompts: Prompts,
    variables: Arc<Variables>,
}
/// The files at `paths`, joined byte for byte.
fn prompt(paths: &[PathBuf], field: &'static str) -> Result<String> {
    let mut text = String::new();
    for path in paths {
        text += &read(path, PROMPT_LIMIT).map_err(|error| error.field(field))?;
        if text.len() > PROMPT_LIMIT {
            return Err(Error::new("InvalidPrompt").field(field).path(path));
        }
    }
    Ok(text)
}

/// One selected profile and the shared settings, with paths resolved.
#[derive(Clone)]
pub struct Config {
    source: Arc<str>,
    /// The files `source` included, and where each was: a snapshot keeps
    /// them, so editing one never changes a session past.
    includes: Vec<(PathBuf, Arc<str>)>,
    pub name: String,
    /// The profiles lh offers, by name: all but the hidden ones, and the
    /// current one.
    pub profiles: Vec<String>,
    /// Host variables and fetched-key redaction shared with delegated children.
    /// A shared runtime supplies the submitting view's environment context.
    pub variables: Arc<Variables>,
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
    /// The file at `path`, merged, with `profile` or else the one the file
    /// picks; any error names the file.
    pub fn load(path: &Path, profile: Option<&str>) -> Result<Self> {
        let path = absolute(path)?;
        let documents = documents(&path)?;
        Self::from_documents(&path, profile, documents, None)
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        Snapshot {
            source: self.source.to_string(),
            includes: (self.includes.iter())
                .map(|(path, source)| Include {
                    path: path.clone(),
                    source: source.to_string(),
                })
                .collect(),
            prompts: self.prompts.clone(),
        }
    }

    pub(crate) fn restore(
        path: &Path,
        profile: &str,
        snapshot: Snapshot,
        variables: Arc<Variables>,
    ) -> Result<Self> {
        snapshot.validate()?;
        let mut documents = Vec::new();
        for include in snapshot.includes {
            let document = Document::new(include.path, include.source, true)?;
            documents.push(document);
        }
        documents.push(Document::new(path.to_owned(), snapshot.source, true)?);
        let restored = Restored {
            prompts: snapshot.prompts,
            variables,
        };
        Self::from_documents(path, Some(profile), documents, Some(restored))
    }

    fn from_documents(
        path: &Path,
        profile: Option<&str>,
        documents: Vec<Document>,
        restored: Option<Restored>,
    ) -> Result<Self> {
        let root = documents.last().ok_or(Error::new("InvalidConfig"))?;
        let source: Arc<str> = root.source.as_str().into();
        let includes: Vec<(PathBuf, Arc<str>)> = (documents[..documents.len() - 1].iter())
            .map(|document| (document.path.clone(), document.source.as_str().into()))
            .collect();
        if source.len() > LIMIT {
            return Err(Error::new("InputLimit").path(path));
        }
        let file = fold(&documents);
        Self::merge(file, profile, path, source, includes, restored)
            .map_err(|error| error.path(path))
    }

    /// The settings without a profile, with `ca_file` resolved, for a
    /// command that needs none.
    pub fn file(path: &Path) -> Result<File> {
        let path = absolute(path)?;
        let file = || {
            let mut layer = open(&path)?;
            layer.profiles = None;
            layer.keys = Some(keys_over_builtin(layer.keys.take()));
            // The same refusal as `merge`, so a command that reads only the
            // file does not accept what `lh run` refuses.
            profile_only(&layer)?;
            File::take(&mut layer.over(builtin()))
        };
        file().map_err(|error| error.path(&path))
    }

    /// The names of the profiles in the file at `path`.
    pub fn names(path: &Path) -> Result<Vec<String>> {
        Ok(profiles(path)?.into_keys().collect())
    }

    /// The names of the profiles in the file at `path` that lh offers.
    /// `current` is always offered.
    pub fn shown(path: &Path, current: &str) -> Result<Vec<String>> {
        Ok(shown(&profiles(path)?, current))
    }

    /// The selected profile over the file over the default. `path` is where
    /// the file was read; its relative paths resolve against its directory.
    fn merge(
        mut file: Layer,
        profile: Option<&str>,
        path: &Path,
        source: Arc<str>,
        includes: Vec<(PathBuf, Arc<str>)>,
        restored: Option<Restored>,
    ) -> Result<Self> {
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
        let profile = Profile::take(&mut merged)?;
        let (prompts, variables) = match restored {
            Some(restored) => (restored.prompts, restored.variables),
            None => (
                Prompts::read(&file)?,
                Arc::new(Variables::new(std::env::vars_os().collect())),
            ),
        };
        prompts.check()?;
        let config = Self {
            source,
            includes,
            profile,
            profiles: names,
            prompts,
            name,
            variables,
            effort: None,
            auto: false,
            file,
            path: path.to_owned(),
        };
        config.validate()?;
        Ok(config)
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

    /// The settings that apply with `profile`, else as `run` picks them, as
    /// a config file lh loads: the file's own fields, then the profile with
    /// every other field. Each line says where its value comes from: the
    /// profile, the file, an include, the default built in, or what lh
    /// derives. Paths are resolved; fields none of them sets are left out.
    pub fn show(path: &Path, profile: Option<&str>) -> Result<String> {
        let cfg = Self::load(path, profile)?;
        let documents = documents(&cfg.path)?;
        let parsed = (documents.iter())
            .map(|document| {
                let bytes = document.source.as_bytes();
                let value = yaml::value(bytes).map_err(|error| error.quote(bytes))?;
                Ok((document, value))
            })
            .collect::<Result<Vec<_>>>()?;
        let default = yaml::value(DEFAULT.as_bytes())?;
        let selected = (parsed.iter().rev()).find_map(|(_, value)| {
            (value.get("profiles")?)
                .get(cfg.name.as_str())
                .filter(|profile| profile.is_mapping())
        });
        fn set(value: Option<&yaml::Value>) -> Option<&yaml::Value> {
            value.filter(|value| !value.is_null())
        }
        // The layer that sets `name`, and its value as written.
        let found = |name: &str| {
            if let Some(value) = set(selected.and_then(|profile| profile.get(name))) {
                return Some((yaml::flow(value), "profile".to_owned()));
            }
            let own = parsed.len() - 1;
            for (index, (document, value)) in parsed.iter().enumerate().rev() {
                if let Some(value) = set(value.get(name)) {
                    let source = match index == own {
                        true => "file".to_owned(),
                        false => crate::error::home(&document.path),
                    };
                    return Some((yaml::flow(value), source));
                }
            }
            set(default.get(name)).map(|value| (yaml::flow(value), "default".to_owned()))
        };
        let (file, profile) = (&cfg.file, &cfg.profile);
        let json = |value: Value| value.to_string();
        let lossy = |path: &PathBuf| json!(path.to_string_lossy());
        let paths = |paths: &Vec<PathBuf>| json(paths.iter().map(lossy).collect());
        let mut top = format!("default: {}  # selected\n", json(json!(cfg.name)));
        let mut rows = String::new();
        for field in Layer::FIELDS {
            let name = field.name;
            let shown = found(name);
            // What lh resolved or derived, where the file's words would not
            // say it: paths against their file, rules in the order read, the
            // launcher a profile names or the one built in, every key's
            // actions, and the threshold the window gives.
            let value = match name {
                "default" | "profiles" | "include" => continue,
                "policy" => Some(file.policy.json()),
                "environment" => {
                    let argv = &profile.environment;
                    let mut words = vec![argv.program.to_string_lossy().into_owned()];
                    words.extend(argv.args.iter().cloned());
                    Some(json(json!(words)))
                }
                "keys" => {
                    let keys = keys_over_builtin(fold(&documents).keys);
                    let keys: BTreeMap<String, Vec<String>> = (keys.into_iter())
                        .map(|(key, chain)| (key, chain.names()))
                        .collect();
                    Some(json(json!(keys)))
                }
                "compact_threshold" => profile.compact_threshold.map(|n| n.0.to_string()),
                "rules" => file.rules.as_ref().map(paths),
                "compact" => file.compact.as_ref().map(paths),
                "resume" => file.resume.as_ref().map(paths),
                "snippets" => shown.as_ref().map(|_| paths(&file.snippets)),
                "ca_file" => file.ca_file.as_ref().map(|path| json(lossy(path))),
                "tool_descriptions" => shown.as_ref().map(|_| {
                    let tools = &file.tool_descriptions;
                    let tools = [
                        ("shell", &tools.shell),
                        ("mcp", &tools.mcp),
                        ("agent", &tools.agent),
                    ];
                    let tools: Map<String, Value> = (tools.into_iter())
                        .filter_map(|(tool, path)| Some((tool.to_owned(), lossy(path.as_ref()?))))
                        .collect();
                    json(Value::Object(tools))
                }),
                _ => shown.as_ref().map(|(value, _)| value.clone()),
            };
            let Some(value) = value else {
                continue;
            };
            let source = match (name, &shown) {
                (_, Some((_, source))) => source.as_str(),
                ("environment", None) => "default",
                _ => "derived",
            };
            match FILE_ONLY.contains(&name) {
                true => top += &format!("{name}: {value}  # {source}\n"),
                false => rows += &format!("    {name}: {value}  # {source}\n"),
            }
        }
        Ok(format!(
            "# profile {} of {}, as lh applies it\n{top}profiles:\n  {}:\n{rows}",
            json(json!(cfg.name)),
            crate::error::home(&cfg.path),
            json(json!(cfg.name)),
        ))
    }
}
impl Layer {
    /// This layer's paths against `base`, the directory of the file that
    /// names them. A program without a slash, of the environment or an MCP
    /// server or a policy program, is left for `PATH`.
    fn resolve(&mut self, base: &Path) -> Result<()> {
        let at = |field: &'static str| {
            move |path: &mut PathBuf| -> Result<()> {
                *path = resolve(base, path).map_err(|error| error.field(field))?;
                Ok(())
            }
        };
        if let Some(path) = self.ca_file.as_mut() {
            at("ca_file")(path)?;
        }
        for (field, paths) in [
            ("rules", self.rules.as_mut()),
            ("compact", self.compact.as_mut()),
            ("resume", self.resume.as_mut()),
            ("snippets", self.snippets.as_mut()),
        ] {
            paths.into_iter().flatten().try_for_each(at(field))?;
        }
        if let Some(tools) = &mut self.tool_descriptions {
            let paths = [&mut tools.shell, &mut tools.mcp, &mut tools.agent];
            paths
                .into_iter()
                .flatten()
                .try_for_each(at("tool_descriptions"))?;
        }
        if let Some(environment) = &mut self.environment
            && environment.program.to_string_lossy().contains('/')
        {
            at("environment")(&mut environment.program)?;
        }
        for server in self.mcp_servers.iter_mut().flat_map(BTreeMap::values_mut) {
            let program = &mut server.command.program;
            if program.to_string_lossy().contains('/') {
                at("mcp_servers")(program)?;
            }
        }
        for argv in self.policy.iter_mut().flat_map(Policy::programs) {
            if argv.program.to_string_lossy().contains('/') {
                at("policy")(&mut argv.program)?;
            }
        }
        // A profile's own paths, against the file that holds it. Parsing
        // refuses a profile inside a profile, so this recurses once.
        for profile in self.profiles.iter_mut().flat_map(BTreeMap::values_mut) {
            profile.resolve(base)?;
        }
        Ok(())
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
    // Depth first from each profile; the path so far is the cycle once a
    // name comes back. A name already cleared is not walked again, so
    // profiles that share children take linear time.
    fn visit<'a>(
        name: &'a str,
        path: &mut Vec<&'a str>,
        cleared: &mut Vec<&'a str>,
        agents: &dyn Fn(&str) -> &'a [String],
    ) -> Result<()> {
        if cleared.contains(&name) {
            return Ok(());
        }
        if let Some(at) = path.iter().position(|seen| *seen == name) {
            let cycle = (path[at..].iter().chain([&name])).copied();
            let cycle = cycle.collect::<Vec<_>>().join(" -> ");
            let error = Error::new("AgentCycle").with(Fact::Detail("profiles", cycle));
            return Err(error.field("agents"));
        }
        path.push(name);
        for child in agents(name) {
            visit(child, path, cleared, agents)?;
        }
        path.pop();
        cleared.push(name);
        Ok(())
    }
    let mut cleared = Vec::new();
    for name in profiles.keys() {
        visit(name, &mut Vec::new(), &mut cleared, &agents)?;
    }
    Ok(())
}
/// The profiles in the file at `path`.
fn profiles(path: &Path) -> Result<BTreeMap<String, Layer>> {
    let path = absolute(path)?;
    let profiles = open(&path).map(|layer| layer.profiles.unwrap_or_default());
    profiles.map_err(|error| error.path(&path))
}
/// The names of `profiles` lh offers, `current` always.
fn shown(profiles: &BTreeMap<String, Layer>, current: &str) -> Vec<String> {
    (profiles.iter())
        .filter(|(name, profile)| name.as_str() == current || profile.hidden != Some(true))
        .map(|(name, _)| name.clone())
        .collect()
}
/// The keys the file names, over the built-in ones: a key the file leaves
/// out keeps its built-in actions.
fn keys_over_builtin(file: Option<BTreeMap<String, Chain>>) -> BTreeMap<String, Chain> {
    let mut keys = builtin().keys.unwrap_or_default();
    keys.extend(file.unwrap_or_default());
    keys
}
/// The default's layer, without its example profiles.
fn builtin() -> Layer {
    let layer = yaml::document::<Layer>(DEFAULT.as_bytes());
    let mut layer = layer.expect("the default configuration parses");
    // The launcher is a profile's, so the shipped default cannot set it at
    // the file's level: a profile that names none runs this.
    layer.environment = layer.environment.or_else(|| {
        let argv = vec!["bash".to_owned(), "-c".to_owned()];
        Some(argv.try_into().expect("the built-in launcher is valid"))
    });
    Layer {
        default: None,
        profiles: None,
        ..layer
    }
}
/// Where the interactive commands keep their files, from the XDG variables or
/// else `HOME`. Relative values are ignored, as the XDG spec requires.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Paths {
    pub config: PathBuf,
    pub sessions: PathBuf,
    /// The ChatGPT login `auth` uses without `--auth-dir`.
    pub auth: PathBuf,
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
                .ok_or(Error::new(error))
        };
        let config = root(config, ".config", "ConfigPathUnavailable")?;
        let state = root(state, ".local/state", "StatePathUnavailable")?;
        Ok(Self {
            config: config.join("lh").join("config.yaml"),
            sessions: state.join("lh").join("sessions"),
            auth: state.join("lh").join("chatgpt"),
        })
    }
}

/// The profile the default configuration selects, and the command that
/// prints its key: what a new user checks first.
pub fn starter() -> (String, Option<String>) {
    let layer = yaml::document::<Layer>(DEFAULT.as_bytes());
    let mut layer = layer.expect("the default configuration parses");
    let name = layer.default.take().expect("the default names a profile");
    let profile = layer
        .profiles
        .as_mut()
        .and_then(|profiles| profiles.remove(&name));
    (name, profile.and_then(|profile| profile.api_key_command))
}
/// Write the default configuration to `path`, and whether it did: one
/// already there as written is kept. One that differs fails, or with
/// `force` moves to `NAME.old`, which must not exist yet; it is replaced
/// only once its old bytes are on disk there, and a failed write leaves it
/// as it was.
pub fn init(path: &Path, force: bool) -> Result<bool> {
    let dir = base(path)?;
    let old = match file::missing(file::read_bytes(path, LIMIT))? {
        Some(old) if old == DEFAULT.as_bytes() => return Ok(false),
        Some(_) if !force => return Err(Error::new("PathAlreadyExists").path(path)),
        old => old,
    };
    file::create_dir(dir)?;
    let Some(old) = old else {
        durable(path, DEFAULT.as_bytes())?;
        sync(dir)?;
        return Ok(true);
    };
    let mut saved = path.to_owned().into_os_string();
    saved.push(".old");
    let saved = PathBuf::from(saved);
    if saved.symlink_metadata().is_ok() {
        return Err(Error::new("PathAlreadyExists").path(&saved));
    }
    durable(&saved, &old)?;
    let mut temporary = path.to_owned().into_os_string();
    temporary.push(format!("-{}.tmp", file::random()?));
    let temporary = PathBuf::from(temporary);
    let replaced = durable(&temporary, DEFAULT.as_bytes())
        .and_then(|()| sync(dir))
        .and_then(|()| std::fs::rename(&temporary, path).map_err(|e| Error::from(e).path(path)));
    if let Err(error) = replaced {
        // The file stays as it was: drop the copy and the temporary.
        let _ = std::fs::remove_file(&temporary);
        let _ = std::fs::remove_file(&saved);
        return Err(error);
    }
    sync(dir)?;
    Ok(true)
}
/// A new private file at `path` holding `bytes`, on disk once this returns;
/// one that fails partway is removed.
fn durable(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let mut options = std::fs::OpenOptions::new();
    let opened = options.write(true).create_new(true).mode(0o600).open(path);
    let mut created = opened.map_err(|error| Error::from(error).path(path))?;
    let written = created.write_all(bytes).and_then(|()| created.sync_all());
    written.map_err(|error| {
        let _ = std::fs::remove_file(path);
        Error::from(error).path(path)
    })
}
/// Put `dir`'s entries on disk: a rename after this cannot outlive the files
/// it depends on.
fn sync(dir: &Path) -> Result<()> {
    let synced = std::fs::File::open(dir).and_then(|dir| dir.sync_all());
    synced.map_err(|error| Error::from(error).path(dir))
}

/// One file a configuration reads: its text, its layer with that file's
/// relative paths resolved, and where it was.
struct Document {
    path: PathBuf,
    source: String,
    layer: Layer,
}
impl Document {
    /// The document in `source`, named `path`. A mistake quotes its line:
    /// configuration holds no secret. A `recorded` one is a session's copy,
    /// which may still set what lh no longer reads.
    fn new(path: PathBuf, source: String, recorded: bool) -> Result<Self> {
        let mut layer = parse(&source, &path, recorded)?;
        layer
            .resolve(base(&path)?)
            .map_err(|error| error.path(&path))?;
        Ok(Self {
            path,
            source,
            layer,
        })
    }
}
/// The file at `path`, parsed.
fn document(path: &Path) -> Result<Document> {
    Document::new(path.to_owned(), read(path, LIMIT)?, false)
}
/// The files a configuration applies, the one named last: what it includes
/// apply beneath it, a later file over an earlier one. Only the file named
/// on the command line includes, so there is no cycle to find.
fn documents(path: &Path) -> Result<Vec<Document>> {
    let root = document(path)?;
    let mut out = Vec::new();
    for name in root.layer.include.clone().unwrap_or_default() {
        let at = |error: Error| error.field("include");
        let path = resolve(base(&root.path)?, &name).map_err(at)?;
        let included = document(&path).map_err(at)?;
        if included.layer.include.is_some() {
            let error = Error::new("NestedInclude").path(&included.path);
            return Err(at(error));
        }
        out.push(included);
    }
    out.push(root);
    Ok(out)
}
/// The layer the documents give: each over the ones before it.
fn fold(documents: &[Document]) -> Layer {
    let mut layer: Option<Layer> = None;
    for document in documents {
        let next = document.layer.clone();
        layer = Some(match layer {
            None => next,
            Some(under) => next.over(under),
        });
    }
    layer.expect("the file's own document")
}
/// The file at `path` with what it includes beneath it.
fn open(path: &Path) -> Result<Layer> {
    documents(path).map(|documents| fold(&documents))
}
fn parse(source: &str, path: &Path, recorded: bool) -> Result<Layer> {
    let bytes = source.as_bytes();
    let layer: Layer = match recorded {
        false => yaml::document(bytes).map_err(|error| removed(error).quote(bytes).path(path))?,
        true => {
            let mut value = yaml::value(bytes).map_err(|error| error.path(path))?;
            forget(&mut value);
            yaml::typed(value).map_err(|error| error.path(path))?
        }
    };
    // Only a profile may set `hidden`, and a profile holds no profile.
    if layer.hidden.is_some() {
        return Err(Error::new("InvalidConfig").field("hidden").path(path));
    }
    let nested = |layer: &Layer| {
        layer
            .profiles
            .as_ref()
            .is_some_and(|profiles| (profiles.values()).any(|profile| profile.profiles.is_some()))
    };
    if nested(&layer) {
        return Err(Error::new("InvalidConfig").field("profiles").path(path));
    }
    Ok(layer)
}
/// A removed setting the parser found unknown, as the refusal that names it
/// and says what to do: the file is the user's to edit.
fn removed(error: Error) -> Error {
    let key = error.facts().iter().find_map(|fact| match fact {
        Fact::Reason(reason) => {
            (REMOVED.into_iter()).find(|key| reason.contains(&format!("unknown field `{key}`")))
        }
        _ => None,
    });
    let Some(key) = key else {
        return error;
    };
    let mut refused = Error::new("RemovedSetting")
        .with(Fact::Reason(format!("lh no longer reads `{key}`")))
        .field(key);
    if let Some(&Fact::Line { line, column }) =
        (error.facts().iter()).find(|fact| matches!(fact, Fact::Line { .. }))
    {
        refused = refused.with(Fact::Line { line, column });
    }
    refused.with(Fact::Detail("fix", "delete this line".into()))
}
/// A recorded document without the removed settings, its own and each
/// profile's.
fn forget(value: &mut yaml::Value) {
    let Some(map) = value.as_mapping_mut() else {
        return;
    };
    for key in REMOVED {
        map.remove(key);
    }
    for profile in (map
        .get_mut("profiles")
        .and_then(yaml::Value::as_mapping_mut))
    .into_iter()
    .flat_map(|profiles| profiles.values_mut())
    {
        forget(profile);
    }
}
/// The directory of the file at `path`, which its relative paths resolve
/// against.
fn base(path: &Path) -> Result<&Path> {
    path.parent().ok_or(Error::new("InvalidPath"))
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

/// URL shape shared by configuration endpoints and session frames.
pub fn endpoint_url(endpoint: &str) -> Result<Url> {
    Url::endpoint(endpoint)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{Action, Rules, Verdict};
    use lh_core::color::Color;
    use serde_json::json;

    /// A config from `source` as the loader reads it, holding no include.
    fn from_source(
        path: &Path,
        profile: Option<&str>,
        source: Arc<str>,
        restored: Option<Restored>,
    ) -> Result<Config> {
        let document = Document::new(path.to_owned(), source.to_string(), false)?;
        Config::from_documents(path, profile, vec![document], restored)
    }
    fn config(value: Value) -> Result<Config> {
        from_source(
            Path::new("/tmp/config.yaml"),
            None,
            value.to_string().into(),
            None,
        )
    }
    fn error(value: Value) -> &'static str {
        config(value).err().unwrap().name()
    }
    /// A file with one profile `a`: a valid endpoint and model plus `fields`.
    fn profile(fields: Value) -> Value {
        let mut profile = json!({"endpoint": "https://provider.invalid/x", "model": "m"});
        profile
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        json!({"profiles": {"a": profile}})
    }

    #[test]
    fn a_profile_starts_only_known_profiles_and_never_itself() {
        let mut file = profile(json!({"agents": ["b"]}));
        file["profiles"]["b"] = json!({"endpoint": "https://provider.invalid/x", "model": "m"});
        file["default"] = json!("a");
        let cfg = config(file.clone()).unwrap();
        assert_eq!(cfg.profile.agents, ["b"]);
        assert_eq!(cfg.profile.max_running_agents.0, 4);
        // `b` has none of its own, so it takes the file's: `b` starts `b`.
        file["agents"] = json!(["b"]);
        let cycle = config(file.clone()).err().unwrap();
        assert_eq!(cycle.name(), "AgentCycle");
        assert!(cycle.to_string().contains("b -> b"), "{cycle}");
        file["profiles"]["b"]["agents"] = json!(["a"]);
        let cycle = config(file.clone()).err().unwrap().to_string();
        assert!(cycle.contains("a -> b -> a"), "{cycle}");
        file["profiles"]["b"]["agents"] = json!(["c"]);
        assert_eq!(error(file), "UnknownProfile");
    }

    #[test]
    fn a_file_that_sets_no_policy_gets_the_default_which_allows_agent_calls() {
        let cfg = config(profile(json!({}))).unwrap();
        assert_eq!(cfg.file.policy.json(), r#"{"agent": "allow"}"#);
        // A policy the file sets replaces the default's whole.
        let cfg = config(profile(json!({"policy": {"shell": "allow"}}))).unwrap();
        assert_eq!(cfg.file.policy.json(), r#"{"shell": "allow"}"#);
    }

    #[test]
    fn compaction_starts_at_four_fifths_of_what_the_window_leaves() {
        let threshold = |fields: Value| {
            let cfg = config(profile(fields)).unwrap();
            cfg.profile.compact_threshold.map(|n| n.0)
        };
        assert_eq!(threshold(json!({})), None);
        assert_eq!(threshold(json!({"context_tokens": 10000})), Some(8000));
        let capped = json!({"context_tokens": 10000, "max_tokens": 5000});
        assert_eq!(threshold(capped), Some(4000));
        let tiny = json!({"context_tokens": 10000, "max_tokens": 9999});
        assert_eq!(threshold(tiny), Some(1));
        // A reply that fills the window leaves no room for the prompt.
        for max_tokens in [10000, 10001] {
            let full = json!({"context_tokens": 10000, "max_tokens": max_tokens});
            let error = config(profile(full)).err().unwrap();
            assert!(error.report(false).contains("max_tokens"), "{error}");
        }
        let set = json!({"context_tokens": 10000, "compact_threshold": 9000});
        assert_eq!(threshold(set), Some(9000));
    }

    #[test]
    fn the_model_placeholder_is_refused_with_what_to_set() {
        let error = config(profile(json!({"model": "MODEL"}))).err().unwrap();
        let report = error.report(false);
        assert!(
            report.contains("model") && report.contains("model id"),
            "{report}"
        );
        assert!(config(profile(json!({"model": "gpt-5"}))).is_ok());
    }

    #[test]
    fn a_profile_over_the_file_over_the_default_each_field_whole() {
        let file = json!({
            "default": "b",
            "endpoint": "https://file.invalid/x",
            "model": "file",
            "notify": false,
            "colors": {"accent": 1},
            "profiles": {
                "a": {},
                "b": {"model": "b", "policy": {"mcp": "allow"}, "colors": {"secondary": 2}},
            },
        });
        // Read from text: a `json!` object sorts its keys, which would hide
        // the file's order. `rm.*` comes first, as the file gives it.
        let policy = r#"{"shell": {"rm.*": "deny", "git status": "allow"}}"#;
        let source = file
            .to_string()
            .replacen('{', &format!("{{\"policy\":{policy},"), 1);
        let load = |name| {
            from_source(
                Path::new("/tmp/c.json"),
                Some(name),
                source.clone().into(),
                None,
            )
            .unwrap()
        };
        let a = load("a");
        assert_eq!(a.profile.endpoint, "https://file.invalid/x");
        assert_eq!(a.profile.model, "file");
        let shell = r#"{"shell": {"rm.*": "deny", "git status": "allow"}}"#;
        assert_eq!(a.file.policy.json(), shell);
        let b = load("b");
        assert_eq!(b.profile.model, "b");
        // A policy a profile sets replaces the file's whole: its shell asks.
        assert_eq!(b.file.policy.json(), r#"{"mcp": "allow"}"#);
        assert!(!b.file.notify);
        // So does an object: the colors the profile leaves out are the
        // built-in ones, not the file's.
        assert_eq!(b.file.colors.secondary, Color::Index(2));
        assert_eq!(b.file.colors.accent, Colors::default().accent);
        assert_eq!(a.file.colors.accent.pool(), [Color::Index(1)]);
        // The default fills the rest.
        assert_eq!(b.file.command_timeout_s, Int(60));
        assert_eq!(b.profile.command_output_bytes, Int(32_768));
    }

    #[test]
    fn only_the_file_sets_its_default_its_profiles_and_its_servers() {
        for field in FILE_ONLY {
            let mut file = profile(json!({}));
            file["profiles"]["a"][field] = json!({});
            if field == "default" {
                file["profiles"]["a"][field] = json!("a");
            }
            if field == "cache_warming" {
                file["profiles"]["a"][field] = json!("streaming");
            }
            if field == "include" {
                file["profiles"]["a"][field] = json!([]);
            }
            let error = config(file).err().unwrap();
            assert_eq!(error.name(), "InvalidConfig");
            assert!(error.report(false).contains(field), "{error}");
        }
        // The built-in example profiles never apply.
        assert_eq!(error(json!({})), "MissingProfile");
        let error = config(json!({"profiles": {"a": {}}})).err().unwrap();
        assert!(error.report(false).contains("endpoint"), "{error}");
    }

    #[test]
    fn prompt_fields_join_their_files_and_unset_ones_are_built_in() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.yaml");
        std::fs::write(tmp.path().join("a.md"), "one\n").unwrap();
        std::fs::write(tmp.path().join("b.md"), "two").unwrap();
        let mut file = profile(json!({"rules": ["a.md", "b.md", "a.md"]}));
        file["compact"] = json!(["b.md"]);
        file["tool_descriptions"] = json!({"mcp": "a.md"});
        std::fs::write(&path, file.to_string()).unwrap();
        let cfg = Config::load(&path, None).unwrap();
        assert_eq!(cfg.prompts.instructions, "one\ntwoone\n");
        assert_eq!(cfg.prompts.compact, "two");
        assert_eq!(cfg.prompts.mcp, "one\n");
        // A tool the field leaves out keeps its built-in description, as
        // does a prompt no field names.
        assert_eq!(cfg.prompts.shell, SHELL);
        assert_eq!(cfg.prompts.resume, RESUME);
        std::fs::remove_file(tmp.path().join("b.md")).unwrap();
        let failed = Config::load(&path, None).err().unwrap();
        assert_eq!(failed.name(), "FileNotFound");
        assert!(failed.report(false).contains("field `rules`"), "{failed}");
        // Unset, every prompt is built in; a profile sets its own.
        let cfg = config(profile(json!({}))).unwrap();
        let built = [INSTRUCTIONS, COMPACT, RESUME, SHELL, MCP, AGENT];
        let prompts = &cfg.prompts;
        let read = [
            &prompts.instructions,
            &prompts.compact,
            &prompts.resume,
            &prompts.shell,
            &prompts.mcp,
            &prompts.agent,
        ];
        assert!(read.iter().zip(built).all(|(read, built)| *read == built));
        let cfg = config(profile(json!({"rules": []}))).unwrap();
        assert_eq!(cfg.prompts.instructions, "");
        // An empty compaction or resume prompt fails, naming its field.
        for field in ["compact", "resume"] {
            let error = config(profile(json!({field: []}))).err().unwrap();
            assert_eq!(error.name(), "InvalidPrompt");
            assert!(error.report(false).contains(field), "{error}");
        }
        assert_eq!(
            error(profile(json!({"tool_descriptions": {"other": "a.md"}}))),
            "InvalidYaml"
        );
    }

    #[test]
    fn rules_are_a_profiles_own_and_never_the_files() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.yaml");
        std::fs::write(tmp.path().join("own.md"), "own\n").unwrap();
        let body = "\x20 a:\n\
                      \x20\x20\x20 endpoint: 'https://p.invalid/x'\n\
                      \x20\x20\x20 model: m\n\
                      \x20\x20\x20 rules: [own.md]\n";
        std::fs::write(&path, format!("profiles:\n{body}")).unwrap();
        let cfg = Config::load(&path, Some("a")).unwrap();
        assert_eq!(cfg.prompts.instructions, "own\n");
        let shown = Config::show(&path, Some("a")).unwrap();
        assert!(shown.contains("own.md\"]  # profile"), "{shown}");
        // A file-level list would be a default no model wrote.
        std::fs::write(&path, format!("rules: [own.md]\nprofiles:\n{body}")).unwrap();
        let failed = Config::load(&path, Some("a")).err().unwrap();
        assert_eq!(failed.name(), "InvalidConfig");
        assert!(failed.report(false).contains("`rules`"), "{failed}");
    }

    #[test]
    fn a_snapshot_uses_the_validated_source_and_all_resolved_prompts_without_reopening_files() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.yaml");
        let prompt = tmp.path().join("prompt.txt");
        std::fs::write(&prompt, "original custom prompt\n").unwrap();
        let source = profile(json!({
            "rules": ["prompt.txt"], "compact": ["prompt.txt"],
            "resume": ["prompt.txt"], "tool_descriptions": {
                "shell": "prompt.txt", "mcp": "prompt.txt", "agent": "prompt.txt"
            }, "command_timeout_s": 2,
        }));
        std::fs::write(&path, source.to_string()).unwrap();
        let mut cfg = Config::load(&path, None).unwrap();
        cfg.prompts.instructions = "instructions taken from the session frame".into();
        let snapshot = cfg.snapshot();
        std::fs::write(&path, "invalid edited config").unwrap();
        std::fs::remove_file(&prompt).unwrap();
        for _ in 0..2 {
            let variables = Arc::new(Variables::new(vec![("MARKER".into(), "view-B".into())]));
            let restored =
                Config::restore(&path, &cfg.name, snapshot.clone(), variables.clone()).unwrap();
            assert_eq!(restored.prompts, cfg.prompts);
            assert_eq!(restored.file.command_timeout_s, cfg.file.command_timeout_s);
            assert_eq!(restored.profile.model, cfg.profile.model);
            assert_eq!(restored.profile.endpoint, cfg.profile.endpoint);
            assert_eq!(restored.name, cfg.name);
            assert_eq!(restored.profiles, cfg.profiles);
            assert_eq!(restored.profile.environment, cfg.profile.environment);
            assert!(Arc::ptr_eq(&restored.variables, &variables));
            let _ = std::fs::remove_file(&path);
        }
    }

    #[test]
    fn snapshot_source_and_prompt_bounds_and_required_compaction_text_are_rechecked() {
        let cfg = config(profile(json!({}))).unwrap();
        for length in [LIMIT - 1, LIMIT, LIMIT + 1] {
            let mut snapshot = cfg.snapshot();
            snapshot
                .source
                .extend(std::iter::repeat_n(' ', length - snapshot.source.len()));
            assert_eq!(snapshot.validate().is_ok(), length <= LIMIT);
        }
        for index in 0..6 {
            for length in [PROMPT_LIMIT - 1, PROMPT_LIMIT, PROMPT_LIMIT + 1] {
                let mut snapshot = cfg.snapshot();
                let prompts = &mut snapshot.prompts;
                let target = [
                    &mut prompts.instructions,
                    &mut prompts.compact,
                    &mut prompts.resume,
                    &mut prompts.shell,
                    &mut prompts.mcp,
                    &mut prompts.agent,
                ]
                .into_iter()
                .nth(index)
                .unwrap();
                *target = "x".repeat(length);
                assert_eq!(snapshot.validate().is_ok(), length <= PROMPT_LIMIT);
            }
        }
        for compact in [true, false] {
            let mut snapshot = cfg.snapshot();
            if compact {
                snapshot.prompts.compact.clear();
            } else {
                snapshot.prompts.resume = " \n".into();
            }
            assert_eq!(snapshot.validate().unwrap_err().name(), "InvalidPrompt");
        }
    }

    #[test]
    fn show_is_a_config_that_loads_and_names_where_each_value_comes_from() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.yaml");
        let mut file = profile(json!({"policy": {"shell": {"ls": "allow"}}, "cost": null}));
        file["policy"] = json!({"shell": "deny"});
        file["notify"] = json!(false);
        file["keys"] = json!({"ctrl+d": []});
        file["default"] = json!("a");
        std::fs::write(&path, file.to_string()).unwrap();
        let shown = Config::show(&path, None).unwrap();
        assert!(shown.starts_with("# profile \"a\" of "), "{shown}");
        for line in [
            "\ndefault: \"a\"  # selected\n",
            "\nprofiles:\n  \"a\":\n",
            "\n    model: \"m\"  # profile\n",
            "\n    policy: {\"shell\": {\"ls\": \"allow\"}}  # profile\n",
            "\n    notify: false  # file\n",
            // A null is unset, so the default applies and says so.
            "\n    command_timeout_s: 60  # default\n",
            "\n    environment: [\"bash\",\"-c\"]  # default\n",
        ] {
            assert!(shown.contains(line), "{line}{shown}");
        }
        // Every key, the file's over the built-in ones.
        let keys = (shown.lines())
            .find(|line| line.starts_with("keys: "))
            .unwrap();
        assert!(
            keys.contains("\"ctrl+d\":[]") && keys.contains("\"esc\":["),
            "{keys}"
        );
        assert!(keys.ends_with("  # file"), "{keys}");
        assert!(!shown.contains("cost:"), "{shown}");
        assert!(!shown.contains("rules:"), "the built-in one: {shown}");
        // What it prints is a config that loads as the same settings.
        let copy = tmp.path().join("shown.yaml");
        std::fs::write(&copy, &shown).unwrap();
        let (cfg, again) = (
            Config::load(&path, None).unwrap(),
            Config::load(&copy, None).unwrap(),
        );
        assert!(crate::turn::frame(&again, &[]) == crate::turn::frame(&cfg, &[]));
        assert_eq!(again.file.policy.json(), cfg.file.policy.json());
        assert!(!again.file.notify);
        let error = Config::show(&path, Some("b")).err().unwrap();
        assert_eq!(error.name(), "UnknownProfile");
        assert!(error.report(false).contains("profiles: a"), "{error}");
        // Without a default, two profiles pick none, as `run` does.
        file["default"] = Value::Null;
        file["profiles"]["b"] = profile(json!({}))["profiles"]["a"].clone();
        std::fs::write(&path, file.to_string()).unwrap();
        let error = Config::show(&path, None).err().unwrap();
        assert_eq!(error.name(), "MissingProfile");
        assert_eq!(
            Config::load(&path, None).err().unwrap().name(),
            "MissingProfile"
        );
    }

    #[test]
    fn a_removed_setting_is_refused_at_its_line_and_no_file_changes() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.yaml");
        let shared = tmp.path().join("shared.yaml");
        let body = "profiles:\n  a:\n    endpoint: https://p.invalid/x\n    model: m\n";
        for (file, include, key, line, at) in [
            (format!("{body}retry_max: 4\n"), "", "retry_max", 5, &path),
            (
                format!("{body}    command_descriptions: true\n"),
                "",
                "command_descriptions",
                5,
                &path,
            ),
            (
                format!("include: [shared.yaml]\n{body}"),
                "idle_timeout_s: 120\n",
                "idle_timeout_s",
                1,
                &shared,
            ),
        ] {
            std::fs::write(&path, &file).unwrap();
            std::fs::write(&shared, include).unwrap();
            let error = Config::load(&path, None).err().unwrap();
            assert_eq!(error.name(), "RemovedSetting");
            let report = error.report(false);
            let field = format!("field `{key}` of {}", crate::error::home(at));
            assert!(report.contains(&field), "{report}");
            assert!(report.contains("\n  fix: delete this line"), "{report}");
            assert!(report.contains(&format!("\n  {line} | ")), "{report}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), file);
            assert_eq!(std::fs::read_to_string(&shared).unwrap(), include);
        }
        // A session's recorded copy still restores, without them.
        std::fs::write(&path, body).unwrap();
        let mut snapshot = Config::load(&path, None).unwrap().snapshot();
        snapshot.source = format!("{body}retry_max: 0\nidle_timeout_s: 1\n");
        let variables = Arc::new(Variables::new(Vec::new()));
        let restored = Config::restore(&path, "a", snapshot, variables).unwrap();
        assert_eq!(restored.file.retry_max, RETRY_MAX);
    }

    #[test]
    fn the_default_is_a_config_and_init_writes_it_alone() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("lh/config.yaml");
        assert!(init(&path, false).unwrap());
        let written: Vec<_> = std::fs::read_dir(tmp.path().join("lh")).unwrap().collect();
        assert_eq!(written.len(), 1);
        let cfg = Config::load(&path, None).unwrap();
        assert_eq!(cfg.name, "claude");
        assert_eq!(cfg.profiles, ["chatgpt", "claude", "openrouter"]);
        assert_eq!(cfg.prompts.instructions, INSTRUCTIONS);
        assert_eq!(cfg.profile.environment.program, Path::new("bash"));
        Config::load(&path, Some("openrouter")).unwrap();
        // ChatGPT ships without a model: the placeholder is refused.
        let error = Config::load(&path, Some("chatgpt")).err().unwrap();
        assert!(error.report(false).contains("model id"), "{error}");
        // The same file again is kept.
        assert!(!init(&path, false).unwrap());
        // A changed one is kept unless forced, and then saved once.
        std::fs::write(&path, "mine").unwrap();
        let error = init(&path, false).err().unwrap();
        assert_eq!(error.name(), "PathAlreadyExists");
        assert!(init(&path, true).unwrap());
        let saved = tmp.path().join("lh/config.yaml.old");
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "mine");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), DEFAULT);
        std::fs::write(&path, "again").unwrap();
        let error = init(&path, true).err().unwrap();
        assert_eq!(error.name(), "PathAlreadyExists");
        assert!(error.report(false).contains("config.yaml.old"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "again");
    }

    #[test]
    fn a_forced_init_that_fails_keeps_the_old_config_and_a_retry_saves_it() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = lh_testkit::tempdir();
        let (dir, path) = (tmp.path().join("lh"), tmp.path().join("lh/config.yaml"));
        init(&path, false).unwrap();
        std::fs::write(&path, "{\"default\": \"mine\"}\n").unwrap();
        // The config's directory takes no new file: saving the config fails
        // before it is touched.
        let mode = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&dir, mode(0o500)).unwrap();
        let failed = init(&path, true);
        std::fs::set_permissions(&dir, mode(0o700)).unwrap();
        assert!(failed.is_err());
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
        assert_eq!(read("config.yaml"), "{\"default\": \"mine\"}\n");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // A retry finishes, and the old config is saved.
        assert!(init(&path, true).unwrap());
        assert_eq!(read("config.yaml.old"), "{\"default\": \"mine\"}\n");
        Config::load(&path, None).unwrap();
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
        let selected = from_source(
            Path::new("/tmp/config.yaml"),
            Some("first"),
            file.to_string().into(),
            None,
        )
        .unwrap();
        assert_eq!(selected.name, "first");
        assert_eq!(selected.profiles, vec!["first", "second"]);
        assert_eq!(selected.profile.model, "one");
        let fallback = config(file).unwrap();
        assert_eq!(fallback.name, "second");
        assert_eq!(fallback.profile.model, "two");
        assert_eq!(config(profile(json!({}))).unwrap().name, "a");
    }

    #[test]
    fn without_a_default_the_one_profile_not_hidden_is_picked() {
        let file = |hidden: &[&str]| {
            let mut file = json!({"profiles": {}});
            for name in ["a", "b", "c"] {
                file["profiles"][name] = json!({"endpoint": "https://x.invalid/v1/chat/completions",
                    "model": name, "hidden": hidden.contains(&name)});
            }
            file
        };
        let load = |hidden: &[&str], profile: Option<&str>| {
            from_source(
                Path::new("/tmp/config.yaml"),
                profile,
                file(hidden).to_string().into(),
                None,
            )
        };
        assert_eq!(load(&["a", "c"], None).unwrap().name, "b");
        assert_eq!(load(&["a", "c"], None).unwrap().profiles, ["b"]);
        // Several to choose from, or none, leave it to the user: the error
        // names them.
        for hidden in [&["a"][..], &["a", "b", "c"]] {
            let error = load(hidden, None).err().unwrap();
            assert_eq!(error.name(), "MissingProfile");
            assert!(error.to_string().contains("a, b, c"), "{error}");
        }
        // Naming one always works: `--profile`, and a default.
        assert_eq!(load(&["a", "b", "c"], Some("c")).unwrap().name, "c");
        let mut named = file(&["a", "b", "c"]);
        named["default"] = json!("b");
        assert_eq!(config(named).unwrap().name, "b");
    }

    #[test]
    fn only_a_profile_is_hidden() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.yaml");
        let mut file = profile(json!({"hidden": true}));
        std::fs::write(&path, file.to_string()).unwrap();
        let show = Config::show(&path, Some("a")).unwrap();
        assert!(show.contains("\n    hidden: true  # profile\n"), "{show}");
        file["hidden"] = json!(false);
        std::fs::write(&path, file.to_string()).unwrap();
        for error in [
            Config::load(&path, None).err().unwrap(),
            Config::names(&path).err().unwrap(),
            Config::file(&path).err().unwrap(),
        ] {
            assert_eq!(error.name(), "InvalidConfig");
            assert!(error.report(false).contains("hidden"), "{error}");
        }
        // Null is no value: the profile is offered.
        std::fs::write(&path, profile(json!({"hidden": null})).to_string()).unwrap();
        assert_eq!(Config::shown(&path, "b").unwrap(), ["a"]);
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
            from_source(
                Path::new("/tmp/config.yaml"),
                profile,
                file.to_string().into(),
                None,
            )
            .err()
            .unwrap()
            .name()
        };
        assert_eq!(choose(Some("three")), "UnknownProfile");
        let unknown = from_source(
            Path::new("/c"),
            Some("three"),
            file.to_string().into(),
            None,
        );
        let unknown = unknown.err().unwrap().report(false);
        assert!(unknown.contains("profiles: one, two"), "{unknown}");
        assert_eq!(choose(Some("bad name")), "UnknownProfile");
        assert_eq!(choose(Some("bad\tname")), "InvalidProfile");
        assert_eq!(choose(Some(" name")), "InvalidProfile");
        let one = json!({"endpoint": "https://x.invalid/a", "model": "m"});
        assert_eq!(
            error(json!({"profiles": {"bad\tname": one}})),
            "InvalidProfile"
        );
        assert_eq!(
            error(json!({"default": "gone", "profiles": {"one": one}})),
            "UnknownProfile"
        );
        assert_eq!(error(json!({"profiles": {}})), "MissingProfile");
        assert_eq!(
            error(json!({"profiles": {"one": one}, "endpoints": "https://x.invalid/a"})),
            "InvalidYaml"
        );
    }

    #[test]
    fn profile_names_are_readable_labels() {
        let one = json!({"endpoint": "https://x.invalid/a", "model": "m"});
        let load = |name: &str| {
            let mut profiles = serde_json::Map::new();
            profiles.insert(name.to_owned(), one.clone());
            from_source(
                Path::new("/tmp/config.yaml"),
                None,
                json!({"profiles": profiles}).to_string().into(),
                None,
            )
            .map(|config| config.name)
        };
        for name in [
            "GLM 5.3 Flash",
            "MiMo V2.6 Pro [EXPENSIVE]",
            "Muse Spark 1.3 Contributor",
        ] {
            assert_eq!(load(name).unwrap(), name);
        }
        let long = "x".repeat(65);
        for name in [".hidden", " lead", "trail ", "two\nlines", long.as_str()] {
            assert_eq!(
                load(name).err().unwrap().name(),
                "InvalidProfile",
                "{name:?}"
            );
        }
    }

    #[test]
    fn an_empty_effort_allowlist_offers_nothing() {
        let mut cfg = config(profile(json!({"reasoning_efforts": []}))).unwrap();
        assert!(cfg.efforts().is_empty());
        assert_eq!(
            cfg.set_effort(Effort::High).unwrap_err().name(),
            "InvalidEffort"
        );
        assert_eq!(
            error(profile(
                json!({"reasoning_effort": "low", "reasoning_efforts": []})
            )),
            "InvalidConfig"
        );
    }

    /// A Claude profile with `fields`.
    fn claude(fields: Value) -> Value {
        let mut profile = json!({"wire": "anthropic_messages", "max_tokens": 1000});
        let fields = fields.as_object().unwrap().clone();
        profile.as_object_mut().unwrap().extend(fields);
        profile
    }
    #[test]
    fn a_claude_profile_caches_for_an_hour_and_offers_its_efforts() {
        let thinking = json!({"thinking": {"type": "adaptive", "display": "summarized"}});
        let cfg = config(profile(claude(json!({"extra_body": thinking})))).unwrap();
        assert_eq!(cfg.profile.effective_cache_ttl(), Some(CacheTtl::OneHour));
        assert_eq!(cfg.efforts(), &Effort::ANTHROPIC);
        let cfg = config(profile(claude(json!({"cache_ttl": "5m"})))).unwrap();
        assert_eq!(
            cfg.profile.effective_cache_ttl(),
            Some(CacheTtl::FiveMinutes)
        );
        assert_eq!(
            config(profile(json!({})))
                .unwrap()
                .profile
                .effective_cache_ttl(),
            None
        );
    }

    #[test]
    fn cache_warming_defaults_to_streaming_and_only_accepts_native_global_modes() {
        assert_eq!(warming::Mode::default(), warming::Mode::Streaming);
        assert_eq!(builtin().cache_warming, Some(warming::Mode::Streaming));
        assert_eq!(
            config(profile(json!({}))).unwrap().file.cache_warming,
            warming::Mode::Streaming
        );
        for mode in warming::Mode::ALL {
            let mut file = profile(json!({}));
            file["cache_warming"] = json!(mode);
            assert_eq!(config(file).unwrap().file.cache_warming, mode);
            let error = config(profile(json!({"cache_warming": mode})))
                .err()
                .unwrap();
            assert_eq!(error.name(), "InvalidConfig");
            assert!(error.report(false).contains("cache_warming"), "{error}");
        }
        for mode in [
            json!("Streaming"),
            json!("on"),
            json!(true),
            json!(0),
            json!({}),
        ] {
            let mut file = profile(json!({}));
            file["cache_warming"] = mode;
            assert_eq!(error(file), "InvalidYaml");
        }
        let mut file = profile(json!({}));
        file["cacheWarming"] = json!("idle");
        assert_eq!(error(file), "InvalidYaml");
        let cfg = from_source(
            Path::new("/tmp/config.yaml"),
            Some("openrouter"),
            DEFAULT.into(),
            None,
        )
        .unwrap();
        assert_eq!(cfg.file.cache_warming, warming::Mode::Streaming);
        assert_eq!(cfg.profile.prompt_cache.unwrap().short, Some(Int(3600)));
    }

    #[test]
    fn cache_warming_file_reads_and_show_report_the_global_default_and_overrides() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.yaml");
        for mode in [None, Some(warming::Mode::Off), Some(warming::Mode::Idle)] {
            let mut file = profile(json!({}));
            if let Some(mode) = mode {
                file["cache_warming"] = json!(mode);
            }
            std::fs::write(&path, file.to_string()).unwrap();
            let expected = mode.unwrap_or_default();
            assert_eq!(Config::file(&path).unwrap().cache_warming, expected);
            let source = if mode.is_some() { "file" } else { "default" };
            let line = format!("\ncache_warming: {}  # {source}\n", json!(expected));
            let shown = Config::show(&path, None).unwrap();
            assert!(shown.contains(&line), "{line}{shown}");
        }
    }

    #[test]
    fn prompt_cache_metadata_rejects_unknown_fields_and_out_of_range_seconds() {
        for tier in ["short", "long"] {
            for seconds in [1, 86400] {
                let mut cache = json!({});
                cache[tier] = json!(seconds);
                let cfg = config(profile(json!({"prompt_cache": cache}))).unwrap();
                let cache = cfg.profile.prompt_cache.unwrap();
                assert_eq!(
                    if tier == "short" {
                        cache.short
                    } else {
                        cache.long
                    },
                    Some(Int(seconds))
                );
            }
            for bad in [
                json!(0),
                json!(86401),
                json!(-1),
                json!(1.5),
                json!("300"),
                json!(true),
            ] {
                let mut cache = json!({});
                cache[tier] = bad;
                assert_eq!(
                    error(profile(json!({"prompt_cache": cache}))),
                    "InvalidYaml"
                );
            }
        }
        for cache in [
            json!({"ttl": 300}),
            json!({"Short": 300}),
            json!([]),
            json!(300),
        ] {
            assert_eq!(
                error(profile(json!({"prompt_cache": cache}))),
                "InvalidYaml"
            );
        }
        let mut cfg = config(profile(json!({"prompt_cache": {"short": 300}}))).unwrap();
        cfg.profile.prompt_cache.as_mut().unwrap().short = Some(Int(0));
        let error = cfg.validate().unwrap_err();
        assert_eq!(error.name(), "InvalidConfig");
        assert!(error.report(false).contains("prompt_cache"), "{error}");
    }

    #[test]
    fn prompt_cache_is_both_scoped_and_replaced_as_a_whole() {
        let mut file = profile(json!({}));
        file["prompt_cache"] = json!({"short": 300, "long": 3600});
        let cfg = config(file.clone()).unwrap();
        assert_eq!(
            cfg.profile.prompt_cache,
            Some(PromptCache {
                short: Some(Int(300)),
                long: Some(Int(3600)),
            })
        );
        file["profiles"]["a"]["prompt_cache"] = json!({"short": 900});
        let cfg = config(file.clone()).unwrap();
        assert_eq!(
            cfg.profile.prompt_cache,
            Some(PromptCache {
                short: Some(Int(900)),
                long: None,
            })
        );
        file["profiles"]["a"]["prompt_cache"] = json!({});
        assert_eq!(
            config(file).unwrap().profile.prompt_cache,
            Some(PromptCache::default())
        );
        assert_eq!(
            config(profile(json!({}))).unwrap().profile.prompt_cache,
            None
        );
    }

    #[test]
    fn explicit_cache_metadata_selects_only_the_recorded_tier_on_every_wire() {
        for wire in Wire::ALL {
            for (cache, short, long) in [
                (json!({"short": 900, "long": 7200}), Some(900), Some(7200)),
                (json!({"short": 900}), Some(900), None),
                (json!({"long": 7200}), None, Some(7200)),
                (json!({}), None, None),
            ] {
                let cfg = config(profile(json!({
                    "endpoint": "https://api.anthropic.com/v1/messages",
                    "wire": wire,
                    "max_tokens": 10,
                    "prompt_cache": cache,
                })))
                .unwrap();
                let mut frame = crate::turn::frame(&cfg, &[]);
                for (ttl, expected) in [
                    (None, short),
                    (Some(CacheTtl::FiveMinutes), short),
                    (Some(CacheTtl::OneHour), long),
                ] {
                    frame.cache_ttl = ttl;
                    let before = frame.clone();
                    assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), expected);
                    assert_eq!(frame, before);
                }
                frame.model = "another-model".into();
                assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), None);
            }
        }
    }

    #[test]
    fn built_in_cache_lifetimes_follow_the_frame_not_profile_edits() {
        let mut cfg = config(profile(claude(json!({
            "endpoint": "https://api.anthropic.com/v1/messages",
        }))))
        .unwrap();
        let mut frame = crate::turn::frame(&cfg, &[]);
        assert_eq!(frame.cache_ttl, Some(CacheTtl::OneHour));
        assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(3600));
        cfg.profile.endpoint = "https://gateway.invalid/messages".into();
        cfg.profile.wire = Wire::ChatCompletions;
        cfg.profile.model = "a-new-model".into();
        cfg.profile.cache_ttl = Some(CacheTtl::FiveMinutes);
        assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(3600));
        frame.cache_ttl = Some(CacheTtl::FiveMinutes);
        assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(300));
        frame.cache_ttl = None;
        assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(300));
        cfg.profile.prompt_cache = Some(PromptCache {
            short: Some(Int(42)),
            long: None,
        });
        // An explicit block for a different model suppresses all fallback.
        assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), None);
    }

    #[test]
    fn built_in_cache_lifetimes_require_direct_https_anthropic_messages() {
        let cfg = config(profile(claude(json!({})))).unwrap();
        let mut frame = crate::turn::frame(&cfg, &[]);
        for endpoint in [
            "https://api.anthropic.com/v1/messages",
            "https://api.anthropic.com:443/v1/messages",
            "https://API.ANTHROPIC.COM/v1/messages",
        ] {
            frame.endpoint = endpoint.into();
            assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(3600));
        }
        for endpoint in [
            "http://api.anthropic.com/v1/messages",
            "https://api.anthropic.com:8443/v1/messages",
            "https://api.us.anthropic.com/v1/messages",
            "https://api.anthropic.com.gateway.invalid/v1/messages",
            "https://api.anthropic.com./v1/messages",
            "https://openrouter.ai/api/v1/chat/completions",
            "https://api.anthropic.com@proxy.invalid/v1/messages",
            "https://api.anthropic.com/v1/messages?route=other",
            "https://api.anthropic.com/v1/messages#other",
            "not-a-url",
        ] {
            frame.endpoint = endpoint.into();
            assert_eq!(
                cfg.profile.prompt_cache_lifetime(&frame),
                None,
                "{endpoint}"
            );
        }
        frame.endpoint = "https://api.anthropic.com/v1/messages".into();
        for wire in Wire::ALL {
            frame.wire = wire;
            let expected = (wire == Wire::AnthropicMessages).then_some(3600);
            assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), expected);
        }
    }

    #[test]
    fn warming_config_and_metadata_never_change_generated_frames_or_history() {
        use lh_core::conversation::{Message, Role};
        let messages = vec![Message::text(Role::User, "unchanged history".into())];
        let before = messages.clone();
        for wire in Wire::ALL {
            let mut cfg = config(profile(json!({
                "wire": wire,
                "max_tokens": 10,
                "extra_body": {"provider_option": "unchanged"},
            })))
            .unwrap();
            let frame = crate::turn::frame(&cfg, &messages);
            let bytes = serde_json::to_vec(&frame).unwrap();
            cfg.file.cache_warming = warming::Mode::Idle;
            cfg.profile.prompt_cache = Some(PromptCache {
                short: Some(Int(900)),
                long: Some(Int(7200)),
            });
            let expected = if wire == Wire::AnthropicMessages {
                7200
            } else {
                900
            };
            assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(expected));
            assert_eq!(crate::turn::frame(&cfg, &messages), frame);
            assert_eq!(serde_json::to_vec(&frame).unwrap(), bytes);
            assert_eq!(messages, before);
            let fields = serde_json::to_value(&frame).unwrap();
            assert!(fields.get("prompt_cache").is_none());
            assert!(fields.get("cache_warming").is_none());
            assert_eq!(
                fields["extra_body"],
                json!({"provider_option": "unchanged"})
            );
        }
    }

    #[test]
    fn warming_fields_and_native_values_reach_the_generated_manual() {
        assert_eq!(warming::Mode::accepts(), "`off` or `streaming` or `idle`");
        assert_eq!(scope("cache_warming"), "file");
        assert_eq!(scope("prompt_cache"), "both");
        let manual = manual();
        assert!(manual.contains("| `cache_warming` | `off` or `streaming` or `idle` | file |"));
        assert!(manual.contains(
            "| `prompt_cache` | a map of `short` and `long`, each 1 to 86400 seconds | both |"
        ));
        assert!(manual.contains("## Cache warming"));
        let layer = Layer::default();
        assert!(!layer.sets("cache_warming"));
        assert!(!layer.sets("prompt_cache"));
        let layer = Layer {
            cache_warming: Some(warming::Mode::Idle),
            prompt_cache: Some(PromptCache::default()),
            ..layer
        };
        assert!(layer.sets("cache_warming"));
        assert!(layer.sets("prompt_cache"));
    }

    #[test]
    fn invalid_profile_fields_name_their_error() {
        let extra = |body: Value| json!({"extra_body": body});
        let responses = |body: Value| json!({"wire": "openai_responses", "extra_body": body});
        let cost = |rates: Value| {
            let mut cost = json!({"input_usd_per_million": 1.0, "output_usd_per_million": 1.0});
            cost.as_object_mut()
                .unwrap()
                .extend(rates.as_object().unwrap().clone());
            json!({"cost": cost})
        };
        let above = |fields: Value| {
            let mut above = json!({"tokens": 10, "input_usd_per_million": 2.0,
                "output_usd_per_million": 2.0});
            above
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            json!({"above": above})
        };
        config(profile(extra(json!({})))).unwrap();
        let bytes = |n: u32| json!({"command_output_bytes": n});
        assert_eq!(
            config(profile(json!({})))
                .unwrap()
                .profile
                .command_output_bytes
                .0,
            32_768
        );
        for n in [1024, 1_048_576] {
            assert_eq!(
                config(profile(bytes(n)))
                    .unwrap()
                    .profile
                    .command_output_bytes
                    .0,
                n
            );
        }
        config(profile(extra(
            json!({"provider": {"only": ["x"]}, "metadata": {}}),
        )))
        .unwrap();
        for (fields, name) in [
            (extra(json!({"model": "other"})), "InvalidExtraBody"),
            (extra(json!({"messages": []})), "InvalidExtraBody"),
            (extra(json!({"stream": false})), "InvalidExtraBody"),
            (extra(json!({"stream_options": {}})), "InvalidExtraBody"),
            (extra(json!({"max_tokens": 1})), "InvalidExtraBody"),
            (extra(json!({"tools": []})), "InvalidExtraBody"),
            (
                extra(json!({"reasoning_effort": "low"})),
                "InvalidExtraBody",
            ),
            (extra(json!({"": 1})), "InvalidExtraBody"),
            (extra(json!({"key": "x".repeat(5000)})), "InvalidExtraBody"),
            (responses(json!({"input": []})), "InvalidExtraBody"),
            (responses(json!({"reasoning": {}})), "InvalidExtraBody"),
            (json!({"reasoning_effort": "extreme"}), "InvalidYaml"),
            (
                json!({"reasoning_efforts": ["low", "low"]}),
                "InvalidConfig",
            ),
            (
                json!({"reasoning_effort": "max", "reasoning_efforts": ["low"]}),
                "InvalidConfig",
            ),
            (
                cost(json!({"input_usd_per_million": -1.0})),
                "InvalidConfig",
            ),
            (
                cost(json!({"cache_read_usd_per_million": -0.1})),
                "InvalidConfig",
            ),
            (cost(json!({"unknown": 1})), "InvalidYaml"),
            (cost(above(json!({"tokens": 0}))), "InvalidYaml"),
            (cost(above(json!({"tokens": 1_000_000_001}))), "InvalidYaml"),
            (cost(above(json!({"tokens": -1}))), "InvalidYaml"),
            (cost(above(json!({"tokens": 1.5}))), "InvalidYaml"),
            (
                cost(above(json!({"input_usd_per_million": -1.0}))),
                "InvalidConfig",
            ),
            (cost(above(json!({"above": {"tokens": 1}}))), "InvalidYaml"),
            (
                cost(json!({"above": {"tokens": 1, "input_usd_per_million": 1.0}})),
                "InvalidYaml",
            ),
            (
                json!({"cost": {"input_usd_per_million": 1.0}}),
                "InvalidYaml",
            ),
            (json!({"api_key_command": ""}), "InvalidCredentialSource"),
            (
                json!({"api_key_command": "a\0b"}),
                "InvalidCredentialSource",
            ),
            (
                json!({"endpoint": "ftp://provider.invalid/x"}),
                "InvalidEndpoint",
            ),
            (
                json!({"endpoint": "http://provider.invalid/x"}),
                "InvalidTransport",
            ),
            (
                json!({"endpoint": "https://user@provider.invalid/x"}),
                "InvalidEndpoint",
            ),
            (json!({"model": ""}), "InvalidConfig"),
            (json!({"max_tokens": 0}), "InvalidYaml"),
            (json!({"max_tokens": 4_294_967_296u64}), "InvalidYaml"),
            (json!({"context_tokens": 0}), "InvalidYaml"),
            (json!({"context_tokens": 1_000_000_001u64}), "InvalidYaml"),
            (json!({"command_output_bytes": 1023}), "InvalidYaml"),
            (json!({"command_output_bytes": 1_048_577}), "InvalidYaml"),
            (json!({"media": ["audio/wav"]}), "InvalidYaml"),
            (
                json!({"media": ["image/png", "image/png"]}),
                "InvalidConfig",
            ),
            (json!({"cache_ttl": "1h"}), "InvalidConfig"),
            (json!({"cache_ttl": "2h"}), "InvalidYaml"),
            (claude(json!({"max_tokens": null})), "InvalidConfig"),
            (claude(json!({"reasoning_effort": "none"})), "InvalidConfig"),
            (
                claude(json!({"reasoning_efforts": ["minimal"]})),
                "InvalidConfig",
            ),
            (claude(extra(json!({"system": []}))), "InvalidExtraBody"),
            (
                claude(extra(json!({"output_config": {}}))),
                "InvalidExtraBody",
            ),
            (
                claude(extra(json!({"cache_control": {}}))),
                "InvalidExtraBody",
            ),
        ] {
            assert_eq!(error(profile(fields.clone())), name, "{fields}");
        }
        // Each names its field.
        for (fields, field) in [
            (json!({"model": ""}), "model"),
            (
                json!({"reasoning_efforts": ["low", "low"]}),
                "reasoning_efforts",
            ),
            (
                json!({"reasoning_effort": "low", "reasoning_efforts": ["high"]}),
                "reasoning_efforts",
            ),
        ] {
            let error = config(profile(fields)).err().unwrap();
            assert!(error.report(false).contains(field), "{error}");
        }
    }

    #[test]
    fn an_output_cap_is_any_positive_whole_number() {
        let cfg = config(profile(json!({"max_tokens": 384_000}))).unwrap();
        assert_eq!(cfg.profile.max_tokens, Some(Int(384_000)));
        assert_eq!(error(profile(json!({"max_tokens": 0}))), "InvalidYaml");
    }

    #[test]
    fn reasoning_effort_is_typed_and_optional() {
        for (text, effort) in [
            ("default", Effort::Default),
            ("none", Effort::Disabled),
            ("minimal", Effort::Minimal),
            ("low", Effort::Low),
            ("medium", Effort::Medium),
            ("high", Effort::High),
            ("xhigh", Effort::XHigh),
            ("max", Effort::Max),
        ] {
            assert_eq!(Effort::parse(text), Some(effort));
            let cfg = config(profile(json!({"reasoning_effort": text}))).unwrap();
            assert_eq!(cfg.profile.reasoning_effort, Some(effort));
        }
        assert_eq!(Effort::parse("extreme"), None);
        assert_eq!(
            config(profile(json!({}))).unwrap().profile.reasoning_effort,
            None
        );
    }

    #[test]
    fn effort_allowlist_bounds_the_picker_and_overrides() {
        let mut cfg = config(profile(json!({
            "reasoning_effort": "low",
            "reasoning_efforts": ["default", "low", "high"],
        })))
        .unwrap();
        assert_eq!(cfg.efforts(), &[Effort::Default, Effort::Low, Effort::High]);
        cfg.set_effort(Effort::High).unwrap();
        assert_eq!(cfg.reasoning_effort(), Some(Effort::High));
        assert_eq!(
            cfg.profile.reasoning_effort,
            Some(Effort::Low),
            "the file's stays"
        );
        let refused = cfg.set_effort(Effort::Max).unwrap_err();
        assert_eq!(refused.name(), "InvalidEffort");
        assert!(
            refused
                .report(false)
                .contains("efforts: default, low, high"),
            "{refused}"
        );
        assert_eq!(config(profile(json!({}))).unwrap().efforts(), &Effort::ALL);
    }

    #[test]
    fn cost_rates_are_optional() {
        let cost = |cost: Value| config(profile(json!({"cost": cost}))).unwrap().profile.cost;
        let full = cost(json!({
            "input_usd_per_million": 1.0,
            "output_usd_per_million": 2.0,
            "cache_read_usd_per_million": 0.1,
            "cache_write_usd_per_million": 1.0,
        }));
        assert_eq!(full.unwrap().cache_read_usd_per_million, Some(0.1));
        let minimal = cost(json!({"input_usd_per_million": 0.0, "output_usd_per_million": 0.0}));
        assert_eq!(minimal.unwrap().cache_write_usd_per_million, None);
        let tiered = cost(json!({
            "input_usd_per_million": 0.1,
            "output_usd_per_million": 0.5,
            "above": {"tokens": 100_000, "input_usd_per_million": 0.5,
                "output_usd_per_million": 2.5, "cache_read_usd_per_million": 0.05},
        }));
        let above = tiered.unwrap().above.unwrap();
        assert_eq!(
            (above.tokens.0, above.cache_read_usd_per_million),
            (100_000, Some(0.05))
        );
        assert_eq!(above.cache_write_usd_per_million, None);
    }

    #[test]
    fn shared_settings_apply_to_every_profile() {
        let cfg = config(json!({
            "default": "https",
            "profiles": {
                "https": {"endpoint": "https://provider.invalid/v1/chat/completions", "model": "m", "api_key_command": "printenv KEY"},
                "plain": {"endpoint": "http://127.0.0.1:8080/v1/chat/completions", "model": "m"},
            },
            "allow_http": true,
            "policy": {"shell": {"git status": "allow", "'my tool'": "ask"}},
        }))
        .unwrap();
        assert_eq!(cfg.name, "https");
        assert!(cfg.file.allow_http);
        assert_eq!(
            Rules::verdict(cfg.file.policy.shell.decide("git status")),
            &Verdict::Action(Action::Allow)
        );
        let file = json!({
            "profiles": {
                "a": {"endpoint": "https://provider.invalid/v1/chat/completions", "model": "m", "api_key_command": "printenv KEY"},
                "b": {"endpoint": "https://provider.invalid/v1/chat/completions", "model": "m"},
            },
        });
        let cfg = from_source(
            Path::new("/tmp/config.yaml"),
            Some("a"),
            file.to_string().into(),
            None,
        )
        .unwrap();
        assert_eq!(cfg.profile.api_key_command.as_deref(), Some("printenv KEY"));
    }

    #[test]
    fn notify_defaults_on_and_can_be_turned_off() {
        let notify = |fields: Value| {
            let mut file = profile(json!({}));
            file.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            config(file).unwrap().file.notify
        };
        assert!(notify(json!({})));
        assert!(!notify(json!({"notify": false})));
        assert!(notify(json!({"notify": true})));
    }

    #[test]
    fn tracing_defaults_off_and_shows_the_winning_layer() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.yaml");
        for (file_value, profile_value, expected, source) in [
            (None, None, false, "default"),
            (Some(false), None, false, "file"),
            (Some(true), None, true, "file"),
            (None, Some(false), false, "profile"),
            (None, Some(true), true, "profile"),
            (Some(false), Some(false), false, "profile"),
            (Some(false), Some(true), true, "profile"),
            (Some(true), Some(false), false, "profile"),
            (Some(true), Some(true), true, "profile"),
        ] {
            let mut file = profile(json!({}));
            if let Some(value) = file_value {
                file["tracing"] = json!(value);
            }
            if let Some(value) = profile_value {
                file["profiles"]["a"]["tracing"] = json!(value);
            }
            std::fs::write(&path, file.to_string()).unwrap();
            assert_eq!(
                Config::load(&path, None).unwrap().file.tracing,
                expected,
                "{file}"
            );
            assert_eq!(
                Config::file(&path).unwrap().tracing,
                file_value.unwrap_or(false),
                "{file}"
            );
            let shown = Config::show(&path, None).unwrap();
            let line = format!("\n    tracing: {expected}  # {source}\n");
            assert!(shown.contains(&line), "{line}{shown}");
        }
    }

    #[test]
    fn tracing_null_inherits_the_file_or_the_builtin_default() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.yaml");
        for file_value in [Value::Null, json!(false), json!(true)] {
            let mut file = profile(json!({"tracing": null}));
            file["tracing"] = file_value.clone();
            std::fs::write(&path, file.to_string()).unwrap();
            let expected = file_value.as_bool().unwrap_or(false);
            assert_eq!(Config::load(&path, None).unwrap().file.tracing, expected);
            assert_eq!(Config::file(&path).unwrap().tracing, expected);
            let source = if file_value.is_null() {
                "default"
            } else {
                "file"
            };
            let shown = Config::show(&path, None).unwrap();
            let line = format!("\n    tracing: {expected}  # {source}\n");
            assert!(shown.contains(&line), "{line}{shown}");
        }
    }

    #[test]
    fn tracing_rejects_nonboolean_values_in_the_file_and_profiles() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.yaml");
        for value in [
            json!("true"),
            json!("false"),
            json!(0),
            json!(1),
            json!(1.5),
            json!([]),
            json!({}),
        ] {
            for in_profile in [false, true] {
                let mut file = profile(json!({}));
                let layer = if in_profile {
                    &mut file["profiles"]["a"]
                } else {
                    &mut file
                };
                layer["tracing"] = value.clone();
                std::fs::write(&path, file.to_string()).unwrap();
                let error = Config::load(&path, None).err().unwrap();
                assert_eq!(error.name(), "InvalidYaml", "{file}");
                assert!(
                    error.report(false).contains("expected a boolean"),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn a_merge_key_reuses_a_block() {
        // `&name` marks a block, `*name` reuses it whole, `<<` adds fields
        // to a copy: the same rates twice, written once.
        let text = "\
default: b
profiles:
  b: &base
    endpoint: https://provider.invalid/x
    model: m
    cost: &rates
      input_usd_per_million: 1.0
      output_usd_per_million: 2.0
  c:
    <<: *base
    model: n
    cost: *rates
";
        let load = |profile| {
            let source: Arc<str> = text.into();
            from_source(Path::new("/tmp/config.yaml"), Some(profile), source, None).unwrap()
        };
        let (b, c) = (load("b"), load("c"));
        assert_eq!(b.profile.model, "m");
        assert_eq!(c.profile.model, "n");
        assert!(c.profile.cost.is_some(), "{:?}", c.profile.cost);
    }

    #[test]
    fn a_duplicate_key_and_a_deep_document_fail() {
        let error = from_source(
            Path::new("/tmp/config.yaml"),
            None,
            "default: a\ndefault: b\n".into(),
            None,
        )
        .err()
        .unwrap();
        assert_eq!(error.name(), "InvalidYaml");
        let deep = format!("default: {}", "[".repeat(70)) + &"]".repeat(70);
        let error = from_source(Path::new("/tmp/config.yaml"), None, deep.into(), None)
            .err()
            .unwrap();
        assert_eq!(error.name(), "InvalidYaml");
        assert!(error.report(false).contains("depth: 64"), "{error}");
    }

    #[test]
    fn an_included_file_applies_beneath_the_one_that_names_it() {
        let tmp = lh_testkit::tempdir();
        std::fs::write(
            tmp.path().join("shared.yaml"),
            "command_timeout_s: 7\nnotify: false\n",
        )
        .unwrap();
        let path = tmp.path().join("config.yaml");
        let file = "\
include: [shared.yaml]
default: a
command_timeout_s: 90
profiles:
  a:
    endpoint: https://provider.invalid/x
    model: m
";
        std::fs::write(&path, file).unwrap();
        let cfg = Config::load(&path, None).unwrap();
        assert_eq!(
            cfg.file.command_timeout_s.0, 90,
            "the file wins over its include"
        );
        assert!(!cfg.file.notify, "the include applies");
        // A file it includes may not include: one level, so no cycle.
        std::fs::write(tmp.path().join("deep.yaml"), "include: [shared.yaml]\n").unwrap();
        std::fs::write(&path, "include: [deep.yaml]\n").unwrap();
        let error = Config::load(&path, None).err().unwrap();
        assert_eq!(error.name(), "NestedInclude");
        assert!(error.report(false).contains("deep.yaml"), "{error}");
    }

    #[test]
    fn transport_needs_no_profile() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.yaml");
        std::fs::write(
            &path,
            br#"{"ca_file": "ca.pem", "proxy_env": true, "profiles": {}}"#,
        )
        .unwrap();
        let file = Config::file(&path).unwrap();
        assert_eq!(file.ca_file, Some(tmp.path().join("ca.pem")));
        assert!(file.proxy_env);
    }

    #[test]
    fn a_profiles_launcher_is_an_argv_resolved_like_any_other_program() {
        let argv = |cfg: Config| {
            let environment = cfg.profile.environment;
            (environment.program, environment.args)
        };
        // The built-in default names a program, not a path: PATH decides
        // where it is, so one file serves every system.
        let default = argv(config(profile(json!({}))).unwrap());
        assert_eq!(default, ("bash".into(), vec!["-c".to_owned()]));
        // A profile's wins whole; a program without a slash is left for PATH.
        let ssh = argv(config(profile(json!({"environment": ["ssh", "-T", "box"]}))).unwrap());
        assert_eq!(ssh, ("ssh".into(), vec!["-T".to_owned(), "box".to_owned()]));
        // Two profiles keep two launchers: a place is a profile.
        let mut places = profile(json!({"environment": ["ssh", "-T", "box"]}));
        places["default"] = json!("a");
        places["profiles"]["b"] =
            profile(json!({"environment": ["env", "-C", "/srv", "sh"]}))["profiles"]["a"].clone();
        let here = config(places.clone()).unwrap();
        let there = from_source(
            Path::new("/tmp/config.yaml"),
            Some("b"),
            places.to_string().into(),
            None,
        )
        .unwrap();
        assert_eq!(here.profile.environment.program, Path::new("ssh"));
        assert_eq!(there.profile.environment.args, ["-C", "/srv", "sh"]);
        // One with a slash is relative to the file. Whether it is there is
        // the spawn's to say, not the parse's: a config loads with a program
        // no system has, and only a call that needs it fails.
        let missing = profile(json!({"environment": ["./missing"]}));
        let resolved = argv(config(missing).unwrap());
        assert_eq!(resolved.0, Path::new("/tmp/missing"));
        for bad in [json!([]), json!([""]), json!(["/bin/sh", "a\0b"])] {
            assert_eq!(error(profile(json!({"environment": bad}))), "InvalidYaml");
        }
        // A file-level launcher is refused, since a session starts through
        // one profile's: in `run`'s load path and in a command's alike.
        let mut file = profile(json!({}));
        file["environment"] = json!(["ssh", "-T", "box"]);
        let failed = config(file.clone()).err().unwrap();
        assert_eq!(failed.name(), "InvalidConfig");
        assert!(
            failed.report(false).contains("field `environment`"),
            "{failed}"
        );
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.yaml");
        std::fs::write(&path, file.to_string()).unwrap();
        let error = Config::load(&path, None).err().unwrap();
        assert_eq!(error.name(), "InvalidConfig");
        assert!(
            error.report(false).contains("field `environment`"),
            "{error}"
        );
        let error = Config::file(&path).err().unwrap();
        assert_eq!(error.name(), "InvalidConfig");
        assert!(
            error.report(false).contains("field `environment`"),
            "{error}"
        );
        // `config show` names the profile as where the launcher came from.
        let own = tmp.path().join("own.yaml");
        std::fs::write(
            &own,
            profile(json!({"environment": ["ssh", "-T", "box"]})).to_string(),
        )
        .unwrap();
        let shown = Config::show(&own, None).unwrap();
        let line = (shown.lines())
            .find(|line| line.contains("environment: "))
            .unwrap_or_default();
        assert!(line.ends_with("# profile"), "{shown}");
        // A field lh no longer reads fails as unknown, naming it.
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.yaml");
        std::fs::write(&path, profile(json!({"shell": "/bin/sh"})).to_string()).unwrap();
        let error = Config::load(&path, None).err().unwrap();
        assert_eq!(error.name(), "InvalidYaml");
        assert!(error.report(false).contains("unknown field `shell`"));
    }

    #[test]
    fn xdg_paths_win_over_home_and_relative_values_are_ignored() {
        let path = |p: &str| Some(PathBuf::from(p));
        let paths = Paths::from(path("/xdg/config"), path("relative"), path("/home/t")).unwrap();
        assert_eq!(paths.config, Path::new("/xdg/config/lh/config.yaml"));
        assert_eq!(
            paths.sessions,
            Path::new("/home/t/.local/state/lh/sessions")
        );
        assert_eq!(paths.auth, Path::new("/home/t/.local/state/lh/chatgpt"));
        let paths = Paths::from(None, None, path("/home/t")).unwrap();
        assert_eq!(paths.config, Path::new("/home/t/.config/lh/config.yaml"));
        assert!(Paths::from(None, None, path("relative")).is_err());
        assert!(Paths::from(path("/c"), None, None).is_err());
    }

    #[test]
    fn the_default_keys_are_the_built_in_table() {
        let keys = builtin().keys.unwrap_or_default();
        let table: BTreeMap<String, Vec<String>> = lh_core::keys::DEFAULTS
            .iter()
            .map(|(key, actions)| {
                let actions = actions.iter().map(|name| (*name).to_owned()).collect();
                ((*key).to_owned(), actions)
            })
            .collect();
        let keys: BTreeMap<String, Vec<String>> = (keys.into_iter())
            .map(|(key, chain)| (key, chain.names()))
            .collect();
        assert_eq!(keys, table, "config.yaml and keys.rs DEFAULTS agree");
    }

    #[test]
    fn the_file_names_the_commands_and_its_profiles_may_not() {
        let mut file = profile(json!({}));
        file["commands"] = json!({"s": "session", "delete": "remove"});
        let aliases = config(file.clone()).unwrap().file.commands;
        assert_eq!(aliases.canonical("s"), Some("session"));
        assert_eq!(aliases.canonical("delete"), Some("remove"));
        assert_eq!(aliases.canonical("session"), Some("session"));
        assert_eq!(aliases.canonical("nope"), None);
        // A profile may not rename what the file names, and a refused alias
        // names its own word.
        let mut refused = file.clone();
        refused["profiles"]["a"]["commands"] = json!({"s": "session"});
        let failed = config(refused).err().unwrap();
        assert_eq!(failed.name(), "InvalidConfig");
        assert!(failed.report(false).contains("`commands`"), "{failed}");
        for (alias, command) in [
            ("session", "new"),
            ("s", "nope"),
            ("", "new"),
            ("a b", "new"),
        ] {
            let mut bad = profile(json!({}));
            bad["commands"] = json!({alias: command});
            let failed = config(bad).err().unwrap();
            assert_eq!(failed.name(), "InvalidAlias", "{alias} {command}");
            assert!(failed.report(false).contains(alias), "{failed}");
        }
    }

    #[test]
    fn a_file_key_replaces_only_its_own_actions() {
        let mut file = profile(json!({}));
        file["keys"] = json!({"ctrl+g": [], "ctrl+e": "editor.open", "esc": ["turn.cancel"]});
        let keys = config(file).unwrap().file.keys;
        let chain = |key: &str| keys.chain(lh_core::keys::Key::parse(key).unwrap()).to_vec();
        let once = |bound| lh_core::keys::Entry {
            bound,
            twice: false,
        };
        assert!(chain("ctrl+g").is_empty());
        assert_eq!(chain("ctrl+e"), [once(lh_core::keys::Bound::EditorOpen)]);
        assert_eq!(chain("esc"), [once(lh_core::keys::Bound::TurnCancel)]);
        assert_eq!(chain("tab").len(), 2, "tab keeps its built-in actions");
    }

    #[test]
    fn a_bad_key_or_action_in_the_file_names_the_field() {
        let mut file = profile(json!({}));
        file["keys"] = json!({"hyper+a": ["app.quit"]});
        assert_eq!(error(file), "InvalidKey");
        let mut file = profile(json!({}));
        file["keys"] = json!({"esc": ["app.nope"]});
        assert_eq!(error(file), "UnknownAction");
        // Keys belong to the file, not to a profile.
        assert_eq!(error(profile(json!({"keys": {}}))), "InvalidConfig");
    }

    #[test]
    fn snippet_entries_resolve_against_the_config_file() {
        let mut file = profile(json!({}));
        file["snippets"] = json!(["snips", "/abs/one.md"]);
        assert_eq!(
            config(file).unwrap().file.snippets,
            [PathBuf::from("/tmp/snips"), PathBuf::from("/abs/one.md")]
        );
        assert!(config(profile(json!({}))).unwrap().file.snippets.is_empty());
    }

    #[test]
    fn colors_are_palette_indexes_hex_or_the_terminal_default() {
        let mut file = profile(json!({}));
        file["colors"] = json!({"background": "#0a0B0c", "secondary": 244, "accent": "default"});
        let colors = config(file).unwrap().file.colors;
        assert_eq!(colors.background, Color::Rgb(10, 11, 12));
        assert_eq!(colors.foreground, Color::Default);
        assert_eq!(colors.secondary, Color::Index(244));
        assert_eq!(colors.accent.pool(), [Color::Default]);
        assert_eq!(
            config(profile(json!({}))).unwrap().file.colors,
            Colors::default()
        );
        // The accent takes one color or a pool, and a session picks from the
        // pool by its own id.
        let mut file = profile(json!({}));
        file["colors"] = json!({"accent": [9, "#ff0000", "default"]});
        let colors = config(file).unwrap().file.colors;
        assert_eq!(
            colors.accent.pool(),
            [Color::Index(9), Color::Rgb(255, 0, 0), Color::Default]
        );
        for bad in [
            json!(256),
            json!(-1),
            json!("#12345"),
            json!("#12345g"),
            json!("red"),
            json!([256]),
            json!([1, "red"]),
        ] {
            let mut file = profile(json!({}));
            file["colors"] = json!({ "accent": bad });
            assert_eq!(error(file), "InvalidYaml", "{bad}");
        }
        let mut file = profile(json!({}));
        file["colors"] = json!({"red": 1});
        assert_eq!(error(file), "InvalidYaml");
    }

    #[test]
    fn a_mistake_names_the_file_and_quotes_its_line() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.yaml");
        let shown = crate::error::home(&path);
        for (body, reason, line) in [
            ("\"version\": 1", "unknown field `version`", 3),
            (
                "\"command_output_bytes\": 17",
                "integer `17`, expected a whole number in 1024..=1048576",
                3,
            ),
            // A duplicate is the map's mistake, not the line's.
            ("\"profiles\": {}, \"profiles\": {}", "duplicate entry", 2),
            // The old name of `secondary` is no alias.
            (
                "\"profiles\": {\"a\": {\"colors\": {\"gray\": 8}}}",
                "unknown field `gray`",
                3,
            ),
        ] {
            std::fs::write(&path, format!("# the old format\n{{\n  {body}\n}}\n")).unwrap();
            let error = Config::load(&path, None).err().unwrap();
            assert_eq!(error.name(), "InvalidYaml");
            let report = error.report(false);
            let head = report.lines().next().unwrap();
            assert!(head.starts_with("InvalidYaml: ") && head.contains(reason));
            assert!(report.contains(&format!("\n  path: {shown}\n  line: {line}, column ")));
            assert!(report.contains(&format!("\n  {line} | ")), "{report}");
        }
    }

    #[test]
    fn mcp_servers_are_checked_as_the_file_loads() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.yaml");
        let load = |servers: Value, mcp: Value| {
            let mut file = profile(json!({"mcp": mcp}));
            file["mcp_servers"] = servers;
            std::fs::write(&path, file.to_string()).unwrap();
            Config::load(&path, None)
        };
        // A program with a slash is the config's; one without, `PATH`'s.
        let servers = json!({
            "files": {"command": ["./bin/files", "--root", "."]},
            "git_2": {"command": ["git-mcp"]},
        });
        let cfg = load(servers.clone(), json!(["files"])).unwrap();
        let files = &cfg.file.mcp_servers["files"].command;
        assert_eq!(files.program, tmp.path().join("bin/files"));
        assert_eq!(files.args, ["--root", "."]);
        assert_eq!(
            cfg.file.mcp_servers["git_2"].command.program,
            Path::new("git-mcp")
        );
        assert_eq!(cfg.profile.mcp.len(), 1);
        // Without `mcp`, a profile has no server.
        let mut file = profile(json!({}));
        file["mcp_servers"] = servers.clone();
        std::fs::write(&path, file.to_string()).unwrap();
        assert!(Config::load(&path, None).unwrap().profile.mcp.is_empty());
        // A bad name, command, or field quotes its line.
        for (servers, reason) in [
            (json!({"a b": {"command": ["x"]}}), "InvalidServerName"),
            (
                json!({&"a".repeat(65): {"command": ["x"]}}),
                "InvalidServerName",
            ),
            (json!({"a": {"command": []}}), "InvalidArgv"),
            (json!({"a": {"command": [""]}}), "InvalidArgv"),
            (json!({"a": {"command": "x"}}), "expected a sequence"),
            (
                json!({"a": {"command": ["x"], "deny": []}}),
                "unknown field `deny`",
            ),
            (
                json!({"a": {"command": ["x"], "env": ["A-B"]}}),
                "InvalidEnvName",
            ),
        ] {
            let error = load(servers, json!([])).err().unwrap();
            assert_eq!(error.name(), "InvalidYaml");
            let report = error.report(false);
            assert!(report.lines().next().unwrap().contains(reason), "{report}");
            assert!(report.contains("\n  1 | {"), "{report}");
        }
        // A profile names only servers the file has, each once.
        let error = load(servers.clone(), json!(["files", "nope"]))
            .err()
            .unwrap();
        assert_eq!(error.name(), "UnknownServer");
        assert!(error.report(false).contains("server: nope"), "{error}");
        let error = load(servers.clone(), json!(["files", "files"]))
            .err()
            .unwrap();
        assert_eq!(error.name(), "InvalidConfig");
        // `SERVER` is `SERVER *`.
        let error = load(servers.clone(), json!(["files *", "files"])).err();
        assert_eq!(error.unwrap().name(), "InvalidConfig");
        // A bad entry quotes its line.
        for (entry, reason) in [
            ("files  x", "InvalidToolPattern"),
            ("files x y", "InvalidToolPattern"),
            ("a,b x", "InvalidServerName"),
            ("", "InvalidServerName"),
        ] {
            let error = load(servers.clone(), json!([entry])).err().unwrap();
            assert_eq!(error.name(), "InvalidYaml");
            let report = error.report(false);
            assert!(report.lines().next().unwrap().contains(reason), "{report}");
        }
        // Entries for one server add up; `env` loads as written.
        let mut servers = servers;
        servers["files"]["env"] = json!(["LINEAR_API_KEY", "_X1"]);
        let cfg = load(servers, json!(["files get_*", "git_2", "files put"])).unwrap();
        let profile = &cfg.profile;
        assert_eq!(profile.servers(), ["files", "git_2"]);
        let shown = [("files", "get_x"), ("files", "put"), ("git_2", "any")];
        assert!(
            shown
                .iter()
                .all(|(server, tool)| profile.shows(server, tool))
        );
        let hidden = [("files", "put_x"), ("files", "ge"), ("other", "get_x")];
        assert!(
            !hidden
                .iter()
                .any(|(server, tool)| profile.shows(server, tool))
        );
        let files = &cfg.file.mcp_servers["files"];
        let env: Vec<&str> = files.env.iter().map(|name| &**name).collect();
        assert_eq!(env, ["LINEAR_API_KEY", "_X1"]);
    }

    #[test]
    fn a_tool_pattern_is_a_name_or_a_start_and_a_star() {
        let pattern = |text: &str| ToolPattern::try_from(text.to_owned()).ok();
        for good in ["*", "get_*", "a", "a.b-c_D9", "x*", &"a".repeat(128)] {
            assert!(pattern(good).is_some(), "{good}");
        }
        let long = format!("{}*", "a".repeat(129));
        for bad in ["", "**", "*a", "a*b", "a**", "a b", "a/b", "é", &long] {
            assert!(pattern(bad).is_none(), "{bad}");
        }
        let all = pattern("*").unwrap();
        assert!(all.matches("anything") && all.matches(""));
        let start = pattern("get_*").unwrap();
        assert!(start.matches("get_") && start.matches("get_and_delete"));
        assert!(!start.matches("get") && !start.matches("forget_x"));
        let exact = pattern("get").unwrap();
        assert!(exact.matches("get") && !exact.matches("get_x"));
        // Variable names: no digit first, no other characters.
        let env = |text: &str| EnvName::try_from(text.to_owned()).is_ok();
        assert!(env("A") && env("_1") && env("lower_Case9"));
        assert!(!env("") && !env("1A") && !env("A=B") && !env("A B") && !env(&"A".repeat(129)));
    }

    #[test]
    fn invocation_variables_start_as_host_bytes_and_clones_share_the_snapshot() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};

        let mut cfg = config(profile(json!({}))).unwrap();
        let current: BTreeMap<_, _> = std::env::vars_os().collect();
        let captured: BTreeMap<_, _> = cfg.variables.iter().cloned().collect();
        assert_eq!(captured, current);
        let bytes = OsString::from_vec(vec![b'v', 0xff]);
        cfg.variables = Arc::new(Variables::new(vec![("NON_UTF8".into(), bytes.clone())]));
        let mut cloned = cfg.clone();
        assert!(Arc::ptr_eq(&cfg.variables, &cloned.variables));
        assert_eq!(cloned.variables.as_slice()[0].1, bytes);
        cloned.variables = Arc::new(Variables::new(Vec::new()));
        assert_eq!(cfg.variables.as_slice().len(), 1);
    }

    #[test]
    fn a_bad_rule_or_missing_file_names_where() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.yaml");
        let shown = crate::error::home(&path);
        let mut file = profile(json!({}));
        file["policy"] = json!({"shell": {"git push": "deny", "ls (": "deny"}});
        std::fs::write(&path, file.to_string()).unwrap();
        let error = Config::load(&path, None).err().unwrap();
        assert!(error.to_string().contains("InvalidRule"), "{error}");
        let many = (0..=crate::policy::RULES).map(|n| (format!("ls {n}"), json!("deny")));
        file["policy"] = json!({"shell": many.collect::<serde_json::Map<_, _>>()});
        std::fs::write(&path, file.to_string()).unwrap();
        assert!(
            Config::load(&path, None)
                .err()
                .unwrap()
                .to_string()
                .contains("RuleLimit")
        );
        file["policy"] = json!({"shell": "deny"});
        file["profiles"]["a"]["rules"] = json!(["gone.md"]);
        std::fs::write(&path, file.to_string()).unwrap();
        let error = Config::load(&path, None).err().unwrap();
        assert_eq!(error.name(), "FileNotFound");
        let gone = crate::error::home(&tmp.path().join("gone.md"));
        assert!(error.report(false).contains(&gone), "{error}");
        let field = format!("in: field `rules` of {shown}");
        assert!(error.report(false).contains(&field), "{error}");
        assert!(
            error
                .facts()
                .contains(&crate::error::Fact::Os(libc::ENOENT))
        );
    }
    /// The page says each field as an entry of its own: its name, what its type
    /// takes, the layer that may set it, and its doc comment.
    #[test]
    fn the_page_says_every_field_and_what_it_takes() {
        let page = man();
        assert!(!page.contains("{{fields}}"), "the marker is not replaced");
        assert!(
            page.contains(".SH \"FIELDS\"\n"),
            "the manual's own heading"
        );
        for field in Layer::FIELDS {
            let entry = format!(
                ".IP \"\\fB{}\\fP\" 2\n.I {} \\(en {}\n.br\n",
                field.name,
                crate::roff::inline(&(field.accepts)()),
                scope(field.name)
            );
            assert!(page.contains(&entry), "{}: {entry}", field.name);
            // Two columns is one fewer than the shortest name, so no name ever
            // shares its line with the phrase under it.
            assert!(
                field.name.len() > 2,
                "{} is too narrow for the indent",
                field.name
            );
        }
        assert!(!page.contains("| ---"), "a table is not a page");
    }

    /// The manual is built from the fields: each row is a field's own doc
    /// comment, and what it takes is its type's, so a field added to `Layer`
    /// reaches the manual without a second text to edit.
    #[test]
    fn the_manual_is_built_from_the_fields_themselves() {
        let manual = manual();
        assert_eq!(MANUAL.matches("{{fields}}").count(), 1);
        assert!(!manual.contains("{{fields}}"), "the marker is not replaced");
        let mut files: Vec<&str> = Vec::new();
        for field in Layer::FIELDS {
            let text = field.doc();
            let takes = (field.accepts)();
            let row = format!(
                "| `{}` | {takes} | {} | {text} |",
                field.name,
                scope(field.name)
            );
            assert!(manual.contains(&row), "{row}");
            assert!(!takes.is_empty(), "{} takes nothing", field.name);
            assert!(!text.is_empty(), "{} has no doc comment", field.name);
            let clean = !text.contains(['|', '"', '\\', '\n']);
            assert!(clean, "{}: {text}", field.name);
            if scope(field.name) == "file" {
                files.push(field.name);
            }
        }
        // The layer the reference names is the one the loader enforces.
        assert_eq!(files, FILE_ONLY.to_vec(), "the file's own fields agree");
        // Every name a field takes comes from the type that reads it.
        let name = |value: Value| value.as_str().expect("a name a file writes").to_owned();
        let mut values: Vec<String> = (Wire::ALL.into_iter())
            .map(|wire| name(json!(wire)))
            .collect();
        values.extend((Effort::ALL.iter()).map(|effort| name(json!(effort))));
        values.extend(
            [CacheTtl::FiveMinutes, CacheTtl::OneHour]
                .into_iter()
                .map(|ttl| name(json!(ttl))),
        );
        values.extend((warming::Mode::ALL.iter()).map(|mode| name(json!(mode))));
        values.extend((crate::media::KINDS.iter()).map(|kind| name(json!(kind))));
        values.extend((lh_core::keys::NAMES.iter()).map(|(action, _)| (*action).to_owned()));
        for value in values {
            let quoted = format!("`{value}`");
            assert!(manual.contains(&quoted), "{quoted} is not in the manual");
        }
    }
}
