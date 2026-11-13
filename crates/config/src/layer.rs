//! One layer of settings as a file writes it, the value types of its fields,
//! and the default built in under every file.
use crate::{document::resolve, manual::Field, yaml};
use lh_core::{
    argv::Argv,
    color::Colors,
    conversation::{server_named, tool_named},
    error::{Error, Result},
    json::Int,
    media::{KINDS, Kind},
    policy::Policy,
    usage::Cost,
    warming,
    wire::{CacheTtl, Effort, Wire},
};
use lh_fields::Fields;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

/// The configuration built in: every field a file leaves out comes from it,
/// and `lh init` writes it.
pub const DEFAULT: &str = include_str!("config.yaml");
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
    /// reference marks both or profile, never one marked file. The file's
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
    /// A URL: where requests go, required. Plain http reaches only a loopback
    /// host unless `allow_http`, and a URL with a character to escape is
    /// refused.
    pub endpoint: Option<String>,
    /// The model's id at the provider; required, 1 to 256 bytes.
    pub model: Option<String>,
    /// The request and reply format; default `chat_completions`.
    pub wire: Option<Wire>,
    /// A shell command that prints the key, at most 4096 bytes. It runs once
    /// per turn, in the config's directory, outside the session's shell.
    /// Left out for a server that wants no key.
    pub api_key_command: Option<String>,
    /// Output cap; required on `anthropic_messages`. The provider's own
    /// ceiling may be smaller, and its 400 names it.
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
    /// this; default `context_tokens` less `compact_reserve`.
    pub compact_threshold: Option<Int<1, 1_000_000_000>>,
    /// Tokens the window keeps free when compaction starts, so the turn that
    /// crosses the threshold still fits; default 32000.
    pub compact_reserve: Option<Int<1, 1_000_000_000>>,
    /// Compaction policy: whole-atom tail tokens (20000), extra user tokens
    /// (0), output masking (false), and an optional same-endpoint summary model.
    pub compaction: Option<lh_core::compaction::Policy>,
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
    /// Each tool's description, in place of the one built in; lh adds the
    /// facts it knows, such as limits.
    pub tool_descriptions: Option<ToolDescriptions>,
    /// Directories the model reads with `load` as `NAME/PATH`, wherever the
    /// shell runs; each directory in one that holds a `SKILL.md` is a skill.
    /// See Mounts below.
    pub mounts: Option<BTreeMap<String, Mount>>,
    /// For each tool, regexes that match a call's whole text and what each
    /// does; see Policy below. A profile's replaces the file's whole, and the
    /// file's replaces the default's, which allows every `agent` call.
    pub policy: Option<Policy>,
    /// A shell command that prints the shell a new session's commands run
    /// through, one word per line: the program, then its arguments, each
    /// command appended last. It runs once, in `/bin/sh` where the `lh` that
    /// starts the session runs, at most 4096 bytes; the session keeps what it
    /// printed, and `/shell` edits it. By default, commands run in `bash`
    /// where the session started; see Shell below.
    pub shell: Option<String>,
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
    /// Elapsed seconds available for starting model retries; default 300, at most 1800.
    /// Zero disables retries. Backoff and Retry-After count against it.
    pub retry_budget_s: Option<Int<0, 1800>>,
    /// Ring the bell and post a desktop notification: for an approval that
    /// waits, and for a turn that ends.
    pub notify: Option<bool>,
    /// Record extra local execution metadata for later analysis; nothing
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
/// A host directory, available to the user and, with `read`, to the model.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(from = "MountValue")]
pub struct Mount {
    pub dir: PathBuf,
    pub model: ModelAccess,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelAccess {
    #[default]
    Read,
    None,
}
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum MountValue {
    Directory(PathBuf),
    Options {
        dir: PathBuf,
        #[serde(default)]
        model: ModelAccess,
    },
}
impl From<MountValue> for Mount {
    fn from(value: MountValue) -> Self {
        match value {
            MountValue::Directory(dir) => Self {
                dir,
                model: ModelAccess::Read,
            },
            MountValue::Options { dir, model } => Self { dir, model },
        }
    }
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
    BTreeMap<String, Mount> => "NAME to DIRECTORY or {dir: DIRECTORY, model: read | none}",
    Colors => "a [color block](#colors)",
    Cost => "a [cost block](#cost)",
    lh_core::compaction::Policy => "{tail_tokens, keep_user_tokens, mask_outputs, summary_model}",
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
        format!("[{}]", either(&spelled(&KINDS)))
    }
}
/// A closed set's names, in the order given, spelled as the file writes them:
/// the serde name each type answers to.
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

/// Fields only the file itself may set, never a profile.
pub(crate) const FILE_ONLY: [&str; 7] = [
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
pub(crate) const PROFILE_ONLY: [&str; 3] = ["hidden", "rules", "shell"];
/// A key's actions: one name, or a list of them.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum Chain {
    One(String),
    Many(Vec<String>),
}
impl Chain {
    pub(crate) fn names(self) -> Vec<String> {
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
/// Exactly one transport, created only when a granted operation runs.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "McpWire")]
pub struct McpServer {
    pub transport: McpTransport,
    pub timeout_s: Option<Int<1, { lh_core::conversation::TIMEOUT_LIMIT }>>,
}
#[derive(Clone, Debug)]
pub enum McpTransport {
    Stdio(Argv),
    Http(RemoteMcp),
}
/// Explicit protocol selection, or one discovery attempt per dialect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpDialect {
    Current,
    Legacy,
}
/// Static request credentials stay private, including in configuration views.
#[derive(Clone, PartialEq, Eq)]
pub struct RemoteMcp {
    pub url: String,
    pub allow_http: bool,
    pub headers: BTreeMap<String, String>,
    pub dialect: Option<McpDialect>,
    pub credential_command: Option<Argv>,
    pub oauth: Option<McpOAuth>,
}
/// Public-client authorization code and refresh, with a pinned issuer.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpOAuth {
    pub issuer: String,
    /// Omit only when the issuer permits public dynamic registration.
    pub client_id: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub callback_port: u16,
}
impl std::fmt::Debug for RemoteMcp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteMcp")
            .field("dialect", &self.dialect)
            .finish_non_exhaustive()
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpWire {
    command: Option<Argv>,
    url: Option<String>,
    allow_http: Option<bool>,
    headers: Option<BTreeMap<String, String>>,
    dialect: Option<McpDialect>,
    credential_command: Option<Argv>,
    oauth: Option<McpOAuth>,
    timeout_s: Option<Int<1, { lh_core::conversation::TIMEOUT_LIMIT }>>,
}
impl TryFrom<McpWire> for McpServer {
    type Error = Error;

    fn try_from(wire: McpWire) -> Result<Self> {
        let transport = match (wire.command, wire.url) {
            (Some(command), None)
                if wire.allow_http.is_none()
                    && wire.headers.is_none()
                    && wire.dialect.is_none()
                    && wire.credential_command.is_none()
                    && wire.oauth.is_none() =>
            {
                McpTransport::Stdio(command)
            }
            (None, Some(url)) => {
                let allow_http = wire.allow_http.unwrap_or(false);
                mcp_url(&url, allow_http)?;
                let headers = wire.headers.unwrap_or_default();
                mcp_headers(&headers)?;
                if wire.credential_command.is_some() && wire.oauth.is_some()
                    || (wire.credential_command.is_some() || wire.oauth.is_some())
                        && headers
                            .keys()
                            .any(|n| n.eq_ignore_ascii_case("authorization"))
                {
                    return Err(Error::new("InvalidMcpServer"));
                }
                if let Some(oauth) = &wire.oauth {
                    mcp_oauth_url(&oauth.issuer)?;
                    if oauth.client_id.as_ref().is_some_and(|id| {
                        id.is_empty()
                            || id.len() > 4096
                            || id.contains("://")
                            || !id.bytes().all(|b| (33..127).contains(&b))
                    }) || oauth.scopes.len() > 32
                        || oauth.scopes.iter().any(|s| !mcp_scope(s))
                    {
                        return Err(Error::new("InvalidMcpOAuth"));
                    }
                }
                McpTransport::Http(RemoteMcp {
                    url,
                    allow_http,
                    headers,
                    dialect: wire.dialect,
                    credential_command: wire.credential_command,
                    oauth: wire.oauth,
                })
            }
            _ => return Err(Error::new("InvalidMcpServer")),
        };

        Ok(Self {
            transport,
            timeout_s: wire.timeout_s,
        })
    }
}
/// An HTTP token, bounded equally for static metadata and MCP annotations.
pub fn mcp_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}
/// Static headers cannot override HTTP framing or MCP routing.
/// The byte budget includes each header's colon, space and CRLF.
pub fn mcp_headers(headers: &BTreeMap<String, String>) -> Result<()> {
    let invalid = || Error::new("InvalidMcpHeaders");
    if headers.len() > 32 {
        return Err(invalid());
    }
    let mut names = BTreeSet::new();
    let mut bytes = 0;
    for (name, value) in headers {
        if !mcp_header_name(name)
            || value.len() > 8192
            || !value.bytes().all(|b| (32..127).contains(&b))
        {
            return Err(invalid());
        }
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "proxy-authorization"
                | "www-authenticate"
                | "proxy-authenticate"
                | "authentication-info"
                | "proxy-authentication-info"
                | "cookie"
                | "set-cookie"
                | "host"
                | "content-type"
                | "content-length"
                | "content-encoding"
                | "accept"
                | "user-agent"
                | "accept-encoding"
                | "connection"
                | "proxy-connection"
                | "keep-alive"
                | "transfer-encoding"
                | "te"
                | "trailer"
                | "upgrade"
                | "expect"
                | "forwarded"
                | "via"
                | "max-forwards"
                | "x-real-ip"
                | "x-original-url"
                | "x-rewrite-url"
                | "x-http-method-override"
                | "x-http-method"
                | "x-method-override"
                | "mcp-protocol-version"
                | "mcp-method"
                | "mcp-name"
                | "mcp-session-id"
        ) || lower.starts_with("x-forwarded-")
            || !names.insert(lower)
        {
            return Err(invalid());
        }
        bytes += name.len() + value.len() + 4;
        if bytes > 32 * 1024 {
            return Err(invalid());
        }
    }
    Ok(())
}
/// HTTPS, or literal loopback HTTP, unless explicitly allowed. No query,
/// userinfo or fragment can hide a configured credential.
pub fn mcp_url(text: &str, allow_http: bool) -> Result<lh_core::url::Url> {
    let url = lh_core::url::Url::endpoint(text)?;
    let loopback = url
        .name()
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    if url.scheme != "https" && !loopback && !allow_http {
        return Err(Error::new("InsecureMcpEndpoint"));
    }
    Ok(url)
}
pub fn mcp_scope(scope: &str) -> bool {
    !scope.is_empty()
        && scope.len() <= 128
        && scope
            .bytes()
            .all(|b| b == 0x21 || (0x23..=0x5b).contains(&b) || (0x5d..=0x7e).contains(&b))
}
/// Authorization metadata and token endpoints never inherit plaintext opt-in.
pub fn mcp_oauth_url(text: &str) -> Result<lh_core::url::Url> {
    let url = lh_core::url::Url::endpoint(text)?;
    if url.scheme != "https" {
        return Err(Error::new("InsecureOAuthEndpoint"));
    }
    Ok(url)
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
    /// The selection as configured, without compiling or merging patterns.
    pub fn as_str(&self) -> &str {
        &self.0
    }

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

impl Layer {
    /// This layer's paths against `base`, the directory of the file that
    /// names them. A program without a slash, of an MCP server or a policy
    /// program, is left for `PATH`.
    pub(crate) fn resolve(&mut self, base: &Path) -> Result<()> {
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
        ] {
            paths.into_iter().flatten().try_for_each(at(field))?;
        }
        for path in self.mounts.iter_mut().flat_map(BTreeMap::values_mut) {
            at("mounts")(&mut path.dir)?;
        }
        if let Some(tools) = &mut self.tool_descriptions {
            let paths = [&mut tools.shell, &mut tools.mcp, &mut tools.agent];
            paths
                .into_iter()
                .flatten()
                .try_for_each(at("tool_descriptions"))?;
        }
        for server in self.mcp_servers.iter_mut().flat_map(BTreeMap::values_mut) {
            let command = match &mut server.transport {
                McpTransport::Stdio(command) => Some(command),
                McpTransport::Http(remote) => remote.credential_command.as_mut(),
            };
            let Some(command) = command else {
                continue;
            };
            let program = &mut command.program;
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
/// The keys the file names, over the built-in ones: a key the file leaves
/// out keeps its built-in actions.
pub(crate) fn keys_over_builtin(file: Option<BTreeMap<String, Chain>>) -> BTreeMap<String, Chain> {
    let mut keys = builtin().keys.unwrap_or_default();
    keys.extend(file.unwrap_or_default());
    keys
}
/// The shell command a profile that names none runs: commands run in the
/// directory the session started in.
pub const SHELL: &str = "printf '%s\\n' env -C \"$PWD\" bash -c";
/// The default's layer, without its example profiles.
pub(crate) fn builtin() -> Layer {
    let layer = yaml::document::<Layer>(DEFAULT.as_bytes());
    let mut layer = layer.expect("the default configuration parses");
    // The shell is a profile's, so the shipped default cannot set it at the
    // file's level: a profile that names none runs this.
    layer.shell = layer.shell.or_else(|| Some(SHELL.into()));
    Layer {
        default: None,
        profiles: None,
        ..layer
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

#[cfg(test)]
#[path = "tests/mcp.rs"]
mod mcp_tests;
