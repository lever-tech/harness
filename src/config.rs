//! One configuration file: shared settings plus named profiles, over the
//! default built into lh. Exactly one profile is selected per invocation.
use crate::{
    conversation::{PROMPT_LIMIT, server_named, tool_named},
    error::{Error, Fact, Result},
    executor::Argv,
    file::{self, absolute, directory, read, resolve},
    http::Url,
    json,
    media::Kind,
    policy::Policy,
    text,
    usage::Cost,
    wire::{CacheTtl, Effort, Wire},
};
use serde::{
    Deserialize,
    de::{self, Unexpected, Visitor},
};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// Bytes of a configuration file.
const LIMIT: usize = 1024 * 1024;
/// The configuration built in: every field a file leaves out comes from it,
/// and `lh init` writes it. Its relative paths name the files of `PROMPTS`.
pub const DEFAULT: &str = include_str!("config.json");
/// The prompt files the default names, by the path it names them with.
pub const PROMPTS: [(&str, &str); 6] = [
    (
        "prompts/instructions.md",
        include_str!("prompts/instructions.md"),
    ),
    ("prompts/compact.md", include_str!("prompts/compact.md")),
    ("prompts/resume.md", include_str!("prompts/resume.md")),
    ("prompts/shell.md", include_str!("prompts/shell.md")),
    ("prompts/mcp.md", include_str!("prompts/mcp.md")),
    ("prompts/agent.md", include_str!("prompts/agent.md")),
];

/// A whole number in `MIN..=MAX`. Out of range fails the parse, so the error
/// quotes the line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Int<const MIN: u32, const MAX: u32>(pub u32);
impl<'de, const MIN: u32, const MAX: u32> Deserialize<'de> for Int<MIN, MAX> {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> std::result::Result<Self, D::Error> {
        decoder.deserialize_u64(Self(MIN))
    }
}
/// Its own visitor: the error comes from inside the number, at its position.
impl<const MIN: u32, const MAX: u32> Visitor<'_> for Int<MIN, MAX> {
    type Value = Self;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "a whole number in {MIN}..={MAX}")
    }
    fn visit_u64<E: de::Error>(self, n: u64) -> std::result::Result<Self, E> {
        let fits = u32::try_from(n).ok().filter(|n| (MIN..=MAX).contains(n));
        fits.map(Self)
            .ok_or_else(|| E::invalid_value(Unexpected::Unsigned(n), &self))
    }
}

/// A terminal color: `"default"`, the terminal's own; a palette index 0–255,
/// which follows the terminal's theme; or `"#rrggbb"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Color {
    Default,
    Index(u8),
    Rgb(u8, u8, u8),
}
impl<'de> Deserialize<'de> for Color {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> std::result::Result<Self, D::Error> {
        decoder.deserialize_any(Color::Default)
    }
}
impl Visitor<'_> for Color {
    type Value = Self;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("\"default\", a palette index 0..=255, or \"#rrggbb\"")
    }
    fn visit_u64<E: de::Error>(self, n: u64) -> std::result::Result<Self, E> {
        let index = u8::try_from(n).map_err(|_| E::invalid_value(Unexpected::Unsigned(n), &self));
        index.map(Self::Index)
    }
    fn visit_str<E: de::Error>(self, text: &str) -> std::result::Result<Self, E> {
        let hex = (text.strip_prefix('#'))
            .filter(|hex| hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()));
        match (text, hex) {
            ("default", _) => Ok(Self::Default),
            (_, Some(hex)) => {
                let byte = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).unwrap();
                Ok(Self::Rgb(byte(0), byte(2), byte(4)))
            }
            _ => Err(E::invalid_value(Unexpected::Str(text), &self)),
        }
    }
}

/// The UI's only colors. By default it uses the terminal's own background and
/// text colors, palette 8 for secondary, and palette yellow (3) for accent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Colors {
    pub background: Color,
    /// Replies, prompts, and commands.
    pub foreground: Color,
    /// Everything around them: output, notes, status.
    pub secondary: Color,
    /// Markers, and whatever needs attention.
    pub accent: Color,
}
impl Default for Colors {
    fn default() -> Self {
        Self {
            background: Color::Default,
            foreground: Color::Default,
            secondary: Color::Index(8),
            accent: Color::Index(3),
        }
    }
}

/// One layer of settings as a file writes it: the built-in default, the
/// file, or one of its profiles. Each field it sets replaces the whole field
/// of the layer under it; `over` stacks them.
macro_rules! layer {
    ($($(#[$doc:meta])* $field:ident: $type:ty,)*) => {
        #[derive(Clone, Default, Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct Layer {
            $($(#[$doc])* pub $field: Option<$type>,)*
        }
        impl Layer {
            /// Every field, in the order `lh config show` prints them.
            const FIELDS: &[&str] = &[$(stringify!($field)),*];
            /// This layer over `under`: a field set here wins whole.
            fn over(self, under: Self) -> Self {
                Self {
                    $($field: self.$field.or(under.$field),)*
                }
            }
            /// Whether this layer sets `field`.
            fn sets(&self, field: &str) -> bool {
                match field {
                    $(stringify!($field) => self.$field.is_some(),)*
                    _ => false,
                }
            }
        }
    };
}
layer! {
    /// Profile used when no `--profile` is given; required when there is
    /// more than one profile. The file's own.
    default: String,
    /// The file's own: the default's are only examples `lh init` writes.
    profiles: BTreeMap<String, Layer>,
    endpoint: String,
    model: String,
    wire: Wire,
    /// A shell command that prints the API key, run once per turn.
    api_key_command: String,
    /// Output cap. The provider is the authority on its own ceiling and
    /// names it in a 400, so only zero and values past `u32` fail here.
    /// Claude requires one.
    max_tokens: Int<1, { u32::MAX }>,
    /// How long Claude keeps the cached prompt; only on its wire.
    cache_ttl: CacheTtl,
    reasoning_effort: Effort,
    /// Allowlist of efforts this model accepts, in picker order.
    reasoning_efforts: Vec<Effort>,
    /// Local rates for a cost estimate when the provider reports none.
    cost: Cost,
    /// Context window, shown against the last response's tokens.
    context_tokens: Int<1, 1_000_000_000>,
    /// Compact mid-turn, after a batch, once the last response's tokens
    /// reach this; unset, four fifths of what the window leaves beside
    /// `max_tokens`.
    compact_threshold: Int<1, 1_000_000_000>,
    /// Bytes of each command's output the model reads, from its start and
    /// end; the output file keeps all of it.
    command_output_bytes: Int<1024, 1_048_576>,
    /// Types of file the model takes. With any, `shell` offers `view`.
    media: Vec<Kind>,
    /// The MCP servers and tools the model may use; none when unset.
    mcp: Vec<McpEntry>,
    /// The profiles this one may start as children; none when unset.
    agents: Vec<String>,
    /// Children of this profile that may run at once.
    max_running_agents: Int<1, 64>,
    /// Left out of what lh lists and picks on its own; naming it still
    /// works. A profile's own.
    hidden: bool,
    extra_body: Map<String, Value>,
    /// The system message: these files, joined byte for byte.
    instructions: Vec<PathBuf>,
    /// The compaction prompt, and the one after a mid-turn compaction.
    compact: Vec<PathBuf>,
    resume: Vec<PathBuf>,
    tool_descriptions: ToolDescriptions,
    /// Dirs and files a `$name` in the prompt reads on Tab.
    snippets: Vec<PathBuf>,
    /// MCP servers a profile's `mcp` may name, by name. The file's own.
    mcp_servers: BTreeMap<ServerName, McpServer>,
    /// For each tool, regexes that match a call's whole text and what each
    /// does: allow, ask, deny, or a program that decides. The last match
    /// wins; a call none matches asks.
    policy: Policy,
    /// Where a new session's commands run. Unset means the directory lh
    /// starts in.
    cwd: PathBuf,
    /// What commands run through: a program and its first arguments; the
    /// command is the last.
    environment: Argv,
    ca_file: PathBuf,
    allow_http: bool,
    allow_http_credentials: bool,
    proxy_env: bool,
    /// Longest silence allowed while waiting for a response or its next
    /// chunk.
    idle_timeout_ms: Int<1, 600_000>,
    /// Default time limit for a shell call, in seconds.
    command_timeout_s: Int<1, { crate::conversation::TIMEOUT_LIMIT }>,
    /// Each call shows the model's one-sentence description. Off shows the
    /// command itself and drops the field from the tool schema.
    command_descriptions: bool,
    /// An approval that waits in the UI rings the bell and posts a desktop
    /// notification.
    notify: bool,
    /// Further attempts per model call after the first. Retries and
    /// continuations after a broken stream share this budget.
    retry_max: Int<0, 16>,
    /// First backoff delay; each further retry doubles it.
    retry_base_ms: Int<1, 60_000>,
    /// Upper bound on any single backoff delay; at least the first.
    retry_max_ms: Int<1, 600_000>,
    colors: Colors,
}
/// Fields only the file itself may set, never a profile.
const FILE_ONLY: [&str; 3] = ["default", "profiles", "mcp_servers"];
/// Fields lh no longer reads, and the field that replaced each.
const REMOVED: [(&str, &str); 3] = [
    ("shell", "environment"),
    ("allow", "policy"),
    ("deny", "policy"),
];
/// Names a snippet once had to replace a prompt.
const PROMPT_NAMES: [&str; 3] = ["instructions", "compact", "resume"];

/// The file that holds each tool's own description; lh adds the facts it
/// knows, such as its limits.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDescriptions {
    pub shell: PathBuf,
    pub mcp: PathBuf,
    /// Unset, the text built in: a file written before `agent` names none.
    #[serde(default)]
    pub agent: Option<PathBuf>,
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
}

/// The rest of the settings, merged: the file's, the profile's over them,
/// and the default's under both.
#[derive(Clone)]
pub struct File {
    pub default: Option<String>,
    pub instructions: Vec<PathBuf>,
    pub compact: Vec<PathBuf>,
    pub resume: Vec<PathBuf>,
    pub tool_descriptions: ToolDescriptions,
    pub snippets: Vec<PathBuf>,
    pub mcp_servers: BTreeMap<ServerName, McpServer>,
    pub policy: Policy,
    pub cwd: Option<PathBuf>,
    pub environment: Argv,
    pub ca_file: Option<PathBuf>,
    pub allow_http: bool,
    pub allow_http_credentials: bool,
    pub proxy_env: bool,
    pub idle_timeout_ms: Int<1, 600_000>,
    pub command_timeout_s: Int<1, { crate::conversation::TIMEOUT_LIMIT }>,
    pub command_descriptions: bool,
    pub notify: bool,
    pub retry_max: Int<0, 16>,
    pub retry_base_ms: Int<1, 60_000>,
    pub retry_max_ms: Int<1, 600_000>,
    pub colors: Colors,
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
            instructions: need(layer.instructions.take(), "instructions")?,
            compact: need(layer.compact.take(), "compact")?,
            resume: need(layer.resume.take(), "resume")?,
            tool_descriptions: need(layer.tool_descriptions.take(), "tool_descriptions")?,
            snippets: layer.snippets.take().unwrap_or_default(),
            mcp_servers: layer.mcp_servers.take().unwrap_or_default(),
            policy: layer.policy.take().unwrap_or_default(),
            cwd: layer.cwd.take(),
            environment: need(layer.environment.take(), "environment")?,
            ca_file: layer.ca_file.take(),
            allow_http: layer.allow_http.unwrap_or_default(),
            allow_http_credentials: layer.allow_http_credentials.unwrap_or_default(),
            proxy_env: layer.proxy_env.unwrap_or_default(),
            idle_timeout_ms: need(layer.idle_timeout_ms, "idle_timeout_ms")?,
            command_timeout_s: need(layer.command_timeout_s, "command_timeout_s")?,
            command_descriptions: need(layer.command_descriptions, "command_descriptions")?,
            notify: need(layer.notify, "notify")?,
            retry_max: need(layer.retry_max, "retry_max")?,
            retry_base_ms: need(layer.retry_base_ms, "retry_base_ms")?,
            retry_max_ms: need(layer.retry_max_ms, "retry_max_ms")?,
            colors: layer.colors.unwrap_or_default(),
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
        // for the turn that crosses it.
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
    fn valid(&self) -> bool {
        let efforts = self.reasoning_efforts.as_deref();
        text::valid(&self.model, 256)
            && efforts.is_none_or(|efforts| valid_efforts(efforts, self.reasoning_effort))
            && self.cost.is_none_or(|cost| cost.valid())
    }
    /// One credential source, and no key over plaintext HTTP unless allowed.
    fn validate_auth(&self, file: &File) -> Result<()> {
        let url = endpoint_url(&self.endpoint).map_err(|e| e.field("endpoint"))?;
        if url.scheme == "http" {
            if !file.allow_http {
                return Err(Error::new("InvalidTransport").field("endpoint"));
            }
            let keyed = self.api_key_command.is_some();
            if keyed && !file.allow_http_credentials && !loopback(&url) {
                return Err(Error::new("PlaintextCredentialsNotAllowed").field("api_key_command"));
            }
        }
        let command = self.api_key_command.as_deref();
        if !command.is_none_or(|command| text::valid(command, 4096)) {
            return Err(Error::new("InvalidCredentialSource").field("api_key_command"));
        }
        Ok(())
    }
}
/// An allowlist without repeats that offers the profile default. An empty
/// allowlist means the model takes no effort setting.
fn valid_efforts(efforts: &[Effort], default: Option<Effort>) -> bool {
    efforts.len() <= Effort::ALL.len()
        && (efforts.iter().enumerate()).all(|(index, effort)| !efforts[..index].contains(effort))
        && default.is_none_or(|effort| efforts.contains(&effort))
}

/// The texts the prompt fields name, read as the configuration loads.
#[derive(Clone, Debug, Default, PartialEq)]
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
        let tools = &file.tool_descriptions;
        let prompts = Self {
            instructions: prompt(&file.instructions, "instructions")?,
            compact: prompt(&file.compact, "compact")?,
            resume: prompt(&file.resume, "resume")?,
            shell: prompt(std::slice::from_ref(&tools.shell), "tool_descriptions")?,
            mcp: prompt(std::slice::from_ref(&tools.mcp), "tool_descriptions")?,
            agent: match &tools.agent {
                Some(path) => prompt(std::slice::from_ref(path), "tool_descriptions")?,
                None => PROMPTS[5].1.into(),
            },
        };
        if prompts.compact.trim().is_empty() || prompts.resume.trim().is_empty() {
            return Err(Error::new("InvalidPrompt"));
        }
        Ok(prompts)
    }
}
/// The files at `paths`, joined byte for byte. A relative path is one the
/// default names, beside it in the binary.
fn prompt(paths: &[PathBuf], field: &'static str) -> Result<String> {
    let mut text = String::new();
    for path in paths {
        let part = match PROMPTS.iter().find(|(name, _)| path == Path::new(name)) {
            Some((_, part)) => (*part).to_owned(),
            None if path.is_relative() => {
                return Err(Error::new("InvalidPrompt").field(field).path(path));
            }
            None => {
                let bytes = read(path, PROMPT_LIMIT).map_err(|error| error.field(field))?;
                String::from_utf8(bytes).map_err(|_| Error::new("InvalidUtf8").path(path))?
            }
        };
        text += &part;
        if text.len() > PROMPT_LIMIT {
            return Err(Error::new("InvalidPrompt").field(field).path(path));
        }
    }
    Ok(text)
}

/// One selected profile and the shared settings, with paths resolved.
#[derive(Clone)]
pub struct Config {
    pub name: String,
    /// The profiles lh offers, by name: all but the hidden ones, and the
    /// current one.
    pub profiles: Vec<String>,
    /// How many hidden profiles `profiles` leaves out.
    pub hidden: usize,
    pub cwd: PathBuf,
    pub profile: Profile,
    /// The effort chosen over the profile's, if any.
    pub effort: Option<Effort>,
    pub file: File,
    pub prompts: Prompts,
    /// The configuration file, which an error names.
    pub path: PathBuf,
}
impl Config {
    pub fn load(path: &Path, profile: Option<&str>) -> Result<Self> {
        Self::read(path, profile, Fallback::Strict)
    }

    /// The settings without a profile, with `ca_file` resolved, for a
    /// command that needs none.
    pub fn file(path: &Path) -> Result<File> {
        let path = absolute(path)?;
        let file = || {
            let mut layer = open(&path)?;
            layer.profiles = None;
            layer.resolve(base(&path)?)?;
            File::take(&mut layer.over(builtin()))
        };
        file().map_err(|error| error.path(&path))
    }

    /// The names of the profiles in the file at `path`.
    pub fn names(path: &Path) -> Result<Vec<String>> {
        Ok(profiles(path)?.into_keys().collect())
    }

    /// The names of the profiles in the file at `path` that lh offers, and
    /// how many it hides. `current` is always offered.
    pub fn shown(path: &Path, current: &str) -> Result<(Vec<String>, usize)> {
        Ok(shown(&profiles(path)?, current))
    }

    /// The UI's start, where a file with no default and several profiles
    /// still works: the profile used last applies, else the first by name
    /// that is not hidden, or the first when all are. Scripts keep the
    /// strict `load`, so a remembered name never changes which model `run`
    /// uses.
    pub fn start(path: &Path, profile: Option<&str>, remembered: Option<&str>) -> Result<Self> {
        Self::read(path, profile, Fallback::Ui(remembered))
    }

    /// The file at `path`, merged; any error names the file.
    fn read(path: &Path, profile: Option<&str>, fallback: Fallback<'_>) -> Result<Self> {
        let path = absolute(path)?;
        let merged = open(&path).and_then(|file| Self::merge(file, profile, fallback, &path));
        merged.map_err(|error| error.path(&path))
    }

    /// The selected profile over the file over the default. `path` is where
    /// the file was read; its relative paths resolve against its directory.
    fn merge(
        mut file: Layer,
        profile: Option<&str>,
        fallback: Fallback<'_>,
        path: &Path,
    ) -> Result<Self> {
        let base = base(path)?;
        let mut profiles = file.profiles.take().unwrap_or_default();
        let name = select(&profiles, file.default.as_deref(), profile, fallback)?;
        let (names, hidden) = shown(&profiles, &name);
        acyclic(&profiles, &file)?;
        let mut selected = profiles.remove(&name).ok_or(Error::new("UnknownProfile"))?;
        if let Some(field) = FILE_ONLY.into_iter().find(|field| selected.sets(field)) {
            return Err(Error::new("InvalidConfig").field(field));
        }
        file.resolve(base)?;
        selected.resolve(base)?;
        // A prompt the user names wins over a snippet of its name; one the
        // default names would quietly lose to the snippet `lh` once read.
        let named = PROMPT_NAMES.map(|field| file.sets(field) || selected.sets(field));
        let environment_named = file.sets("environment") || selected.sets("environment");
        let mut merged = selected.over(file).over(builtin());
        let file = File::take(&mut merged)?;
        let profile = Profile::take(&mut merged)?;
        for (field, named) in PROMPT_NAMES.into_iter().zip(named) {
            if !named {
                snippet_prompt(&file.snippets, field)?;
            }
        }
        let cwd = match &file.cwd {
            Some(cwd) => cwd.clone(),
            None => std::env::current_dir()?,
        };
        let named = file.cwd.is_some();
        directory(&cwd).map_err(|error| if named { error.field("cwd") } else { error })?;
        check_program(&file.environment.program, environment_named)?;
        let config = Self {
            profile,
            profiles: names,
            hidden,
            prompts: Prompts::read(&file)?,
            name,
            cwd,
            effort: None,
            file,
            path: path.to_owned(),
        };
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        let (file, profile) = (&self.file, &self.profile);
        if file.retry_max_ms.0 < file.retry_base_ms.0 || !profile.valid() {
            return Err(Error::new("InvalidConfig"));
        }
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

    /// Apply an effort override, refusing values this profile does not offer.
    pub fn set_effort(&mut self, effort: Effort) -> Result<()> {
        if !self.efforts().contains(&effort) {
            return Err(Error::new("InvalidEffort"));
        }
        self.profile.reasoning_effort = Some(effort);
        self.effort = Some(effort);
        Ok(())
    }

    /// The settings that apply with `profile`, else as `run` picks them,
    /// one per line with where each comes from: the profile, the file, or
    /// the default built in. Fields none of them sets are left out; lists
    /// keep their order.
    pub fn show(path: &Path, profile: Option<&str>) -> Result<String> {
        let cfg = Self::read(path, profile, Fallback::Strict)?;
        let raw = |bytes: &[u8]| json::document::<Map<String, Value>>(&uncomment(bytes));
        let file = raw(&read(&cfg.path, LIMIT)?).map_err(|error| error.path(&cfg.path))?;
        let default = raw(DEFAULT.as_bytes())?;
        let selected = (file.get("profiles"))
            .and_then(|profiles| profiles.get(&cfg.name))
            .and_then(Value::as_object);
        let mut out = format!(
            "// profile {:?} of {}\n{{\n",
            cfg.name,
            crate::error::home(&cfg.path)
        );
        for field in Layer::FIELDS.iter().filter(|field| **field != "profiles") {
            let layers = [(selected, "profile"), (Some(&file), "file")];
            let default = (!FILE_ONLY.contains(field)).then_some((Some(&default), "default"));
            // A null is an unset field, as the loader reads it.
            let found = (layers.into_iter().chain(default)).find_map(|(layer, source)| {
                let value = layer?.get(*field).filter(|value| !value.is_null())?;
                Some((value, source))
            });
            if let Some((value, source)) = found {
                // Rules print in the order lh read them, which a map sorts.
                let value = match *field {
                    "policy" => cfg.file.policy.json(),
                    _ => value.to_string(),
                };
                out += &format!("  {field:?}: {value}, // {source}\n");
            }
        }
        out += "}\n";
        Ok(out)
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
        if self
            .cwd
            .as_ref()
            .is_some_and(|cwd| cwd.as_os_str().is_empty())
        {
            return Err(Error::new("InvalidConfig").field("cwd"));
        }
        for (field, path) in [
            ("cwd", self.cwd.as_mut()),
            ("ca_file", self.ca_file.as_mut()),
        ] {
            path.map(at(field)).transpose()?;
        }
        for (field, paths) in [
            ("instructions", self.instructions.as_mut()),
            ("compact", self.compact.as_mut()),
            ("resume", self.resume.as_mut()),
            ("snippets", self.snippets.as_mut()),
        ] {
            paths.into_iter().flatten().try_for_each(at(field))?;
        }
        if let Some(tools) = &mut self.tool_descriptions {
            [&mut tools.shell, &mut tools.mcp]
                .into_iter()
                .chain(tools.agent.as_mut())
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
    // name comes back.
    fn visit<'a>(
        name: &'a str,
        path: &mut Vec<&'a str>,
        agents: &dyn Fn(&str) -> &'a [String],
    ) -> Result<()> {
        if let Some(at) = path.iter().position(|seen| *seen == name) {
            let cycle = (path[at..].iter().chain([&name])).copied();
            let cycle = cycle.collect::<Vec<_>>().join(" -> ");
            let error = Error::new("AgentCycle").with(Fact::Detail("profiles", cycle));
            return Err(error.field("agents"));
        }
        path.push(name);
        for child in agents(name) {
            visit(child, path, agents)?;
        }
        path.pop();
        Ok(())
    }
    for name in profiles.keys() {
        visit(name, &mut Vec::new(), &agents)?;
    }
    Ok(())
}
/// The profiles in the file at `path`.
fn profiles(path: &Path) -> Result<BTreeMap<String, Layer>> {
    let path = absolute(path)?;
    let profiles = open(&path).map(|layer| layer.profiles.unwrap_or_default());
    profiles.map_err(|error| error.path(&path))
}
/// The names of `profiles` lh offers, `current` always, and how many it hides.
fn shown(profiles: &BTreeMap<String, Layer>, current: &str) -> (Vec<String>, usize) {
    let visible: Vec<String> = (profiles.iter())
        .filter(|(name, profile)| name.as_str() == current || profile.hidden != Some(true))
        .map(|(name, _)| name.clone())
        .collect();
    let hidden = profiles.len() - visible.len();
    (visible, hidden)
}
/// The default's layer, without its example profiles.
fn builtin() -> Layer {
    let layer = json::document::<Layer>(&uncomment(DEFAULT.as_bytes()));
    let layer = layer.expect("the default configuration parses");
    Layer {
        default: None,
        profiles: None,
        ..layer
    }
}
/// A snippet named like the prompt `field` once replaced it; now it would
/// quietly not, so it fails until the file names that prompt itself.
fn snippet_prompt(snippets: &[PathBuf], field: &'static str) -> Result<()> {
    let mut paths = snippets.iter().map(|entry| match entry.is_dir() {
        true => entry.join(field),
        false => entry.clone(),
    });
    match paths.find(|path| path.is_file() && path.ends_with(field)) {
        Some(path) => Err(Error::new("PromptSnippet").field(field).path(&path)),
        None => Ok(()),
    }
}
/// The environment's program, when it has a slash, must be a file. The
/// default's bash is the one a system without bash lacks: then the error
/// names the `sh` setting, unless the config set `environment` itself.
fn check_program(program: &Path, named: bool) -> Result<()> {
    if !program.to_string_lossy().contains('/') || program.is_file() {
        return Ok(());
    }
    let error = Error::new("InvalidEnvironment").path(program);
    let sh = r#""environment": ["/bin/sh", "-c"]"#;
    Err(match named {
        true => error.field("environment"),
        false => error.with(Fact::Detail("set", sh.into())),
    })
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
            config: app_path(&config, "config.json"),
            sessions: app_path(&state, "sessions"),
            auth: state.join("lh").join("chatgpt"),
        })
    }
}

/// `root/lh/rest`, or the `root/harness/rest` an earlier version wrote while
/// that is the only one there: a config and its sessions survive the rename,
/// and nothing is orphaned. Remove once no user
/// can still have the old directory.
fn app_path(root: &Path, rest: &str) -> PathBuf {
    let new = root.join("lh").join(rest);
    let old = root.join("harness").join(rest);
    if new.exists() || !old.exists() {
        new
    } else {
        old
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

/// Write the default configuration to `path` and the prompt files it names
/// beside it, and return the files written. One already there as written is
/// kept; one that differs fails, or with `force` moves to `NAME.old`, which
/// must not exist yet. Conflicts are checked before anything is written. The
/// prompts go first and the config last, so a config never names a missing
/// prompt. A file is replaced only once its old bytes are on disk as
/// `NAME.old`, and a failed write removes what it began.
pub fn init(path: &Path, force: bool) -> Result<Vec<PathBuf>> {
    let dir = base(path)?;
    let files = PROMPTS
        .map(|(name, text)| (dir.join(name), text))
        .into_iter()
        .chain([(path.to_owned(), DEFAULT)]);
    let mut writes = Vec::new();
    for (path, text) in files {
        let old = match file::missing(file::read_bytes(&path, LIMIT))? {
            Some(old) if old == text.as_bytes() => continue,
            Some(_) if !force => return Err(Error::new("PathAlreadyExists").path(&path)),
            old => old,
        };
        let mut saved = path.clone().into_os_string();
        saved.push(".old");
        let saved = PathBuf::from(saved);
        if old.is_some() && saved.symlink_metadata().is_ok() {
            return Err(Error::new("PathAlreadyExists").path(&saved));
        }
        writes.push((path, text, old.map(|old| (saved, old))));
    }
    for (path, text, old) in &writes {
        let dir = base(path)?;
        file::create_dir(dir)?;
        let Some((saved, old)) = old else {
            durable(path, text.as_bytes())?;
            continue;
        };
        durable(saved, old)?;
        let mut temporary = path.clone().into_os_string();
        temporary.push(format!("-{}.tmp", file::random()?));
        let temporary = PathBuf::from(temporary);
        let replaced = durable(&temporary, text.as_bytes())
            .and_then(|()| sync(dir))
            .and_then(|()| {
                std::fs::rename(&temporary, path).map_err(|e| Error::from(e).path(path))
            });
        if let Err(error) = replaced {
            // The file stays as it was: drop the copy and the temporary.
            let _ = std::fs::remove_file(&temporary);
            let _ = std::fs::remove_file(saved);
            return Err(error);
        }
        sync(dir)?;
    }
    Ok(writes.into_iter().map(|(path, ..)| path).collect())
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

/// The file at `path`. A mistake quotes its line: configuration holds no
/// secret.
fn open(path: &Path) -> Result<Layer> {
    let bytes = read(path, LIMIT)?;
    let text = uncomment(&bytes);
    removed(&text).map_err(|error| error.path(path))?;
    let layer: Layer = (json::document(&text)).map_err(|error| error.quote(&bytes).path(path))?;
    // Only a profile may set `hidden`.
    if layer.hidden.is_some() {
        return Err(Error::new("InvalidConfig").field("hidden").path(path));
    }
    Ok(layer)
}
/// A field lh no longer reads, in the file or a profile, fails by name with
/// the field that replaced it. A file that does not parse is left to the
/// parser, which quotes its line.
fn removed(bytes: &[u8]) -> Result<()> {
    let Ok(Value::Object(file)) = json::value(bytes) else {
        return Ok(());
    };
    let profiles = file.get("profiles").and_then(Value::as_object);
    let profiles = profiles.into_iter().flat_map(Map::values);
    let layers = std::iter::once(&file).chain(profiles.filter_map(Value::as_object));
    for layer in layers {
        if let Some((field, by)) = REMOVED.iter().find(|(field, _)| layer.contains_key(*field)) {
            let error = Error::new("RemovedField").field(field);
            let error = error.with(Fact::Detail("replaced by", (*by).into()));
            // A word prefix moved as is would allow `git status; rm -rf ~`.
            return Err(match *by {
                "policy" => error.with(Fact::Detail(
                    "see",
                    "the safe argument class in README.md, Policy and execution".into(),
                )),
                _ => error,
            });
        }
    }
    // A server's `allow` became the policy's rules for its tools.
    let servers = file.get("mcp_servers").and_then(Value::as_object);
    let mut servers = servers
        .into_iter()
        .flat_map(Map::values)
        .filter_map(Value::as_object);
    if servers.any(|server| server.contains_key("allow")) {
        let error = Error::new("RemovedField").field("allow");
        return Err(error.with(Fact::Detail("replaced by", "policy.mcp".into())));
    }
    Ok(())
}
/// The directory of the file at `path`, which its relative paths resolve
/// against.
fn base(path: &Path) -> Result<&Path> {
    path.parent().ok_or(Error::new("InvalidPath"))
}

fn loopback(url: &Url) -> bool {
    matches!(url.host.as_str(), "127.0.0.1" | "[::1]" | "localhost")
}
/// A profile name: a label shown as written. At most 64 characters, no
/// control characters, no leading or trailing space, and never starting with
/// a dot.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 64
        && !name.starts_with('.')
        && !name.starts_with(char::is_whitespace)
        && !name.ends_with(char::is_whitespace)
        && !name.chars().any(char::is_control)
}
/// Where a file that names no default and holds several profiles falls back.
/// A script must not change which profile it uses, so it fails instead.
pub enum Fallback<'a> {
    Strict,
    /// The UI repeats the profile used last, when the file still offers it.
    Ui(Option<&'a str>),
}
/// The profile named by `--profile`, else the file default, else the
/// fallback: the only profile, or the UI's, or the file's first by name.
/// The UI's own pick skips a hidden profile, unless all are.
fn select(
    profiles: &BTreeMap<String, Layer>,
    default: Option<&str>,
    requested: Option<&str>,
    fallback: Fallback<'_>,
) -> Result<String> {
    if profiles.is_empty() {
        return Err(Error::new("MissingProfile"));
    }
    if profiles.keys().any(|name| !valid_name(name)) {
        return Err(Error::new("InvalidProfile"));
    }
    if let Some(name) = requested.or(default) {
        if !valid_name(name) {
            return Err(Error::new("InvalidProfile"));
        }
        return (profiles.contains_key(name))
            .then(|| name.to_owned())
            .ok_or(Error::new("UnknownProfile"));
    }
    if profiles.len() == 1 {
        return Ok(profiles.keys().next().unwrap().clone());
    }
    // No default, several profiles. The UI repeats the profile used last,
    // when this file still offers it and it is not hidden, else takes the
    // first by name that is not hidden (the first when all are).
    let Fallback::Ui(remembered) = fallback else {
        return Err(Error::new("MissingProfile"));
    };
    let offered = |name: &&str| profiles.get(*name).is_some_and(|p| p.hidden != Some(true));
    if let Some(name) = remembered.filter(offered) {
        return Ok(name.to_owned());
    }
    let mut names = profiles.keys().map(String::as_str);
    let first = names.clone().find(offered).or(names.next());
    Ok(first.expect("checked non-empty").to_owned())
}

/// URL shape shared by configuration endpoints and session headers.
pub fn endpoint_url(endpoint: &str) -> Result<Url> {
    let url = Url::parse(endpoint)?;
    if url.query.is_some() {
        return Err(Error::new("InvalidEndpoint"));
    }
    Ok(url)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{Action, Rules, Verdict};
    use serde_json::json;

    fn config(value: Value) -> Result<Config> {
        Config::merge(
            serde_json::from_value(value).map_err(|_| Error::new("InvalidJson"))?,
            None,
            Fallback::Strict,
            Path::new("/tmp/config.json"),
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
    fn compaction_starts_at_four_fifths_of_what_the_window_leaves() {
        let threshold = |fields: Value| {
            let cfg = config(profile(fields)).unwrap();
            cfg.profile.compact_threshold.map(|n| n.0)
        };
        assert_eq!(threshold(json!({})), None);
        assert_eq!(threshold(json!({"context_tokens": 10000})), Some(8000));
        let capped = json!({"context_tokens": 10000, "max_tokens": 5000});
        assert_eq!(threshold(capped), Some(4000));
        let full = json!({"context_tokens": 10000, "max_tokens": 10000});
        assert_eq!(threshold(full), Some(1));
        let set = json!({"context_tokens": 10000, "compact_threshold": 9000});
        assert_eq!(threshold(set), Some(9000));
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
        let policy: Policy = crate::json::document(policy.as_bytes()).unwrap();
        let load = |name| {
            let mut layer: Layer = serde_json::from_value(file.clone()).unwrap();
            layer.policy = Some(policy.clone());
            Config::merge(
                layer,
                Some(name),
                Fallback::Strict,
                Path::new("/tmp/c.json"),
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
        assert_eq!(b.file.colors.accent, Color::Index(3));
        assert_eq!(a.file.colors.accent, Color::Index(1));
        // The default fills the rest.
        assert_eq!(b.file.retry_max, Int(4));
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
    fn prompt_fields_join_their_files_byte_for_byte() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("config.json");
        std::fs::write(tmp.path().join("a.md"), "one\n").unwrap();
        std::fs::write(tmp.path().join("b.md"), "two").unwrap();
        let mut file = profile(json!({}));
        file["instructions"] = json!(["a.md", "b.md", "a.md"]);
        file["tool_descriptions"] = json!({"shell": "b.md", "mcp": "a.md"});
        std::fs::write(&path, file.to_string()).unwrap();
        let cfg = Config::load(&path, None).unwrap();
        assert_eq!(cfg.prompts.instructions, "one\ntwoone\n");
        assert_eq!(cfg.prompts.shell, "two");
        // A relative path the file names is beside it, never built in.
        file["tool_descriptions"]["mcp"] = json!("prompts/mcp.md");
        std::fs::write(&path, file.to_string()).unwrap();
        let failed = Config::load(&path, None).err().unwrap();
        assert_eq!(failed.name(), "FileNotFound");
        assert!(
            failed.report(false).contains("field `tool_descriptions`"),
            "{failed}"
        );
        file["tool_descriptions"]["mcp"] = json!("a.md");
        std::fs::write(&path, file.to_string()).unwrap();
        std::fs::remove_file(tmp.path().join("b.md")).unwrap();
        let failed = Config::load(&path, None).err().unwrap();
        assert_eq!(failed.name(), "FileNotFound");
        assert!(
            failed.report(false).contains("field `instructions`"),
            "{failed}"
        );
        // The default's prompts are built in.
        let cfg = config(profile(json!({}))).unwrap();
        assert_eq!(cfg.prompts.instructions, PROMPTS[0].1);
        assert_eq!(cfg.prompts.compact, PROMPTS[1].1);
        assert_eq!(cfg.prompts.mcp, PROMPTS[4].1);
        // A profile sets its own; an empty compaction prompt fails.
        let mut file = profile(json!({"compact": []}));
        file["instructions"] = json!([]);
        assert_eq!(error(file), "InvalidPrompt");
        let cfg = config(profile(json!({"instructions": []}))).unwrap();
        assert_eq!(cfg.prompts.instructions, "");
    }

    #[test]
    fn a_snippet_named_like_a_prompt_fails_until_the_file_names_that_prompt() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("config.json");
        std::fs::create_dir(tmp.path().join("snippets")).unwrap();
        std::fs::write(tmp.path().join("snippets/compact"), "mine").unwrap();
        std::fs::write(tmp.path().join("mine.md"), "mine").unwrap();
        let mut file = profile(json!({}));
        file["snippets"] = json!(["snippets"]);
        std::fs::write(&path, file.to_string()).unwrap();
        let error = Config::load(&path, None).err().unwrap();
        assert_eq!(error.name(), "PromptSnippet");
        assert!(error.report(false).contains("field `compact`"), "{error}");
        file["compact"] = json!(["mine.md"]);
        std::fs::write(&path, file.to_string()).unwrap();
        assert_eq!(Config::load(&path, None).unwrap().prompts.compact, "mine");
    }

    #[test]
    fn show_names_where_each_field_comes_from() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("config.json");
        let mut file = profile(json!({"policy": {"shell": {"ls": "allow"}}, "retry_max": null}));
        file["policy"] = json!({"shell": "deny"});
        file["notify"] = json!(false);
        file["default"] = json!("a");
        std::fs::write(&path, file.to_string()).unwrap();
        let shown = Config::show(&path, None).unwrap();
        assert!(shown.starts_with("// profile \"a\" of "), "{shown}");
        for line in [
            "  \"default\": \"a\", // file\n",
            "  \"model\": \"m\", // profile\n",
            "  \"policy\": {\"shell\": {\"ls\": \"allow\"}}, // profile\n",
            "  \"notify\": false, // file\n",
            // A null is unset, so the default applies and says so.
            "  \"retry_max\": 4, // default\n",
            "  \"instructions\": [\"prompts/instructions.md\"], // default\n",
        ] {
            assert!(shown.contains(line), "{line}{shown}");
        }
        assert!(!shown.contains("\"profiles\""), "{shown}");
        assert!(!shown.contains("\"cwd\""), "{shown}");
        let error = Config::show(&path, Some("b")).err().unwrap();
        assert_eq!(error.name(), "UnknownProfile");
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
    fn the_default_is_a_config_and_init_writes_it_with_its_prompts() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("lh/config.json");
        let written = init(&path, false).unwrap();
        assert_eq!(written.len(), 1 + PROMPTS.len());
        let cfg = Config::load(&path, None).unwrap();
        assert_eq!(cfg.name, "claude");
        assert_eq!(cfg.profiles, ["chatgpt", "claude", "openrouter"]);
        assert_eq!(cfg.prompts.instructions, PROMPTS[0].1);
        assert_eq!(
            cfg.file.instructions,
            [tmp.path().join("lh/prompts/instructions.md")]
        );
        assert_eq!(cfg.cwd, std::env::current_dir().unwrap());
        for name in ["openrouter", "chatgpt"] {
            Config::load(&path, Some(name)).unwrap();
        }
        // The same files again are kept.
        assert!(init(&path, false).unwrap().is_empty());
        // A changed one is kept unless forced, and then saved once.
        let prompt = tmp.path().join("lh/prompts/compact.md");
        std::fs::write(&prompt, "mine").unwrap();
        let error = init(&path, false).err().unwrap();
        assert_eq!(error.name(), "PathAlreadyExists");
        assert_eq!(init(&path, true).unwrap(), std::slice::from_ref(&prompt));
        let saved = tmp.path().join("lh/prompts/compact.md.old");
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "mine");
        assert_eq!(std::fs::read_to_string(&prompt).unwrap(), PROMPTS[1].1);
        std::fs::write(&prompt, "again").unwrap();
        let error = init(&path, true).err().unwrap();
        assert_eq!(error.name(), "PathAlreadyExists");
        assert!(error.report(false).contains("compact.md.old"), "{error}");
        assert_eq!(std::fs::read_to_string(&prompt).unwrap(), "again");
    }

    #[test]
    fn a_failed_write_stops_before_the_config_and_a_retry_finishes() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("lh/config.json");
        // A dangling link where the config goes: the prompts are written,
        // then the config write fails.
        std::fs::create_dir_all(tmp.path().join("lh")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("nowhere"), &path).unwrap();
        assert!(init(&path, false).is_err());
        let prompt = tmp.path().join("lh/prompts/compact.md");
        assert_eq!(std::fs::read_to_string(&prompt).unwrap(), PROMPTS[1].1);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(init(&path, false).unwrap(), std::slice::from_ref(&path));
        Config::load(&path, None).unwrap();
    }

    #[test]
    fn a_forced_init_that_fails_keeps_the_old_config_and_a_retry_saves_it() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = crate::test_support::tempdir();
        let (dir, path) = (tmp.path().join("lh"), tmp.path().join("lh/config.json"));
        init(&path, false).unwrap();
        let prompt = dir.join("prompts/compact.md");
        std::fs::write(&prompt, "my prompt").unwrap();
        std::fs::write(&path, "{\"default\": \"mine\"}\n").unwrap();
        // The config's directory takes no new file: the prompt is replaced,
        // then saving the config fails before it is touched.
        let mode = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&dir, mode(0o500)).unwrap();
        let failed = init(&path, true);
        std::fs::set_permissions(&dir, mode(0o700)).unwrap();
        assert!(failed.is_err());
        assert_eq!(std::fs::read_to_string(&prompt).unwrap(), PROMPTS[1].1);
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
        assert_eq!(read("prompts/compact.md.old"), "my prompt");
        assert_eq!(read("config.json"), "{\"default\": \"mine\"}\n");
        let mut left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        left.retain(|entry| entry.file_name() != "prompts");
        assert_eq!(left.len(), 1, "{left:?}");
        // A retry finishes, and the old config is saved.
        assert_eq!(init(&path, true).unwrap(), std::slice::from_ref(&path));
        assert_eq!(read("config.json.old"), "{\"default\": \"mine\"}\n");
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
        let selected = Config::merge(
            serde_json::from_value(file.clone()).unwrap(),
            Some("first"),
            Fallback::Strict,
            Path::new("/tmp/config.json"),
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
    fn a_default_always_wins_over_the_profile_used_last() {
        let file = json!({
            "default": "second",
            "profiles": {
                "first": {"endpoint": "https://first.invalid/v1/chat/completions", "model": "one"},
                "second": {"endpoint": "https://second.invalid/v1/chat/completions", "model": "two"},
            },
        });
        let load = |remembered: Option<&str>| {
            Config::merge(
                serde_json::from_value(file.clone()).unwrap(),
                None,
                Fallback::Ui(remembered),
                Path::new("/tmp/config.json"),
            )
            .unwrap()
            .name
        };
        // `--profile` beats the default; the default beats the last used one.
        assert_eq!(load(Some("first")), "second");
        assert_eq!(
            Config::merge(
                serde_json::from_value(file.clone()).unwrap(),
                Some("first"),
                Fallback::Ui(Some("first")),
                Path::new("/tmp/config.json"),
            )
            .unwrap()
            .name,
            "first"
        );
    }

    #[test]
    fn a_remembered_profile_only_decides_an_ambiguous_config() {
        // One shared record: a config that names a profile ignores it, so
        // two configs with a profile of the same name cannot disagree.
        let one = json!({
            "default": "work",
            "profiles": {"work": {"endpoint": "https://a.invalid/v1/chat/completions", "model": "one"}},
        });
        let resolved = Config::merge(
            serde_json::from_value(one).unwrap(),
            None,
            Fallback::Ui(Some("work")),
            Path::new("/tmp/config.json"),
        )
        .unwrap();
        assert_eq!(resolved.name, "work");
        assert_eq!(resolved.profile.model, "one");
    }

    #[test]
    fn without_a_default_the_last_used_profile_wins_else_the_first() {
        let file = json!({
            "profiles": {
                "first": {"endpoint": "https://first.invalid/v1/chat/completions", "model": "one"},
                "second": {"endpoint": "https://second.invalid/v1/chat/completions", "model": "two"},
            },
        });
        let load = |remembered: Option<&str>| {
            Config::merge(
                serde_json::from_value(file.clone()).unwrap(),
                None,
                Fallback::Ui(remembered),
                Path::new("/tmp/config.json"),
            )
            .unwrap()
            .name
        };
        // Names sort, so `first` is what no memory falls back to.
        assert_eq!(load(None), "first");
        assert_eq!(load(Some("second")), "second");
        // A name this file no longer has is ignored, as is a malformed one.
        assert_eq!(load(Some("gone")), "first");
        assert_eq!(load(Some(".hidden")), "first");
        // A single profile is still taken, memory or not.
        let one = json!({"profiles": {"only": {"endpoint": "https://x.invalid/a", "model": "m"}}});
        assert_eq!(
            Config::merge(
                serde_json::from_value(one).unwrap(),
                None,
                Fallback::Ui(Some("other")),
                Path::new("/tmp/config.json"),
            )
            .unwrap()
            .name,
            "only"
        );
    }

    #[test]
    fn the_own_pick_skips_hidden_profiles_and_naming_one_works() {
        let file = |hidden: &[&str]| {
            let mut file = json!({"profiles": {}});
            for name in ["a", "b", "c"] {
                file["profiles"][name] = json!({"endpoint": "https://x.invalid/v1/chat/completions",
                    "model": name, "hidden": hidden.contains(&name)});
            }
            file
        };
        let load = |hidden: &[&str], profile: Option<&str>, remembered: Option<&str>| {
            let file = serde_json::from_value(file(hidden)).unwrap();
            let path = Path::new("/tmp/config.json");
            Config::merge(file, profile, Fallback::Ui(remembered), path).unwrap()
        };
        // Hidden, neither the first by name nor the one used last is picked.
        assert_eq!(load(&["a"], None, None).name, "b");
        assert_eq!(load(&["a", "c"], None, Some("c")).name, "b");
        assert_eq!(load(&["a"], None, Some("c")).name, "c");
        // Only the others are offered; the hidden are counted.
        let cfg = load(&["a", "c"], None, None);
        assert_eq!((cfg.profiles, cfg.hidden), (vec!["b".to_owned()], 2));
        // All hidden, the first by name.
        assert_eq!(load(&["a", "b", "c"], None, Some("c")).name, "a");
        // Naming one always works: `--profile`, and a default for a script.
        assert_eq!(load(&["a", "b", "c"], Some("c"), Some("b")).name, "c");
        let mut named = file(&["a", "b", "c"]);
        named["default"] = json!("b");
        assert_eq!(config(named).unwrap().name, "b");
    }

    #[test]
    fn only_a_profile_is_hidden() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("config.json");
        let mut file = profile(json!({"hidden": true}));
        std::fs::write(&path, file.to_string()).unwrap();
        let show = Config::show(&path, Some("a")).unwrap();
        assert!(show.contains("  \"hidden\": true, // profile\n"), "{show}");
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
        assert_eq!(
            Config::shown(&path, "b").unwrap(),
            (vec!["a".to_owned()], 0)
        );
    }

    #[test]
    fn a_script_keeps_the_strict_selection() {
        // The UI falls back; `run` must not, or a remembered name would
        // change which model a script uses.
        let file = json!({
            "profiles": {
                "first": {"endpoint": "https://first.invalid/v1/chat/completions", "model": "one"},
                "second": {"endpoint": "https://second.invalid/v1/chat/completions", "model": "two"},
            },
        });
        let file = serde_json::from_value(file).unwrap();
        assert_eq!(
            Config::merge(file, None, Fallback::Strict, Path::new("/tmp"))
                .err()
                .unwrap()
                .name(),
            "MissingProfile"
        );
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
            let file = serde_json::from_value(file.clone()).unwrap();
            Config::merge(
                file,
                profile,
                Fallback::Strict,
                Path::new("/tmp/config.json"),
            )
            .err()
            .unwrap()
            .name()
        };
        assert_eq!(choose(Some("three")), "UnknownProfile");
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
            "InvalidJson"
        );
    }

    #[test]
    fn profile_names_are_readable_labels() {
        let one = json!({"endpoint": "https://x.invalid/a", "model": "m"});
        let load = |name: &str| {
            let mut profiles = serde_json::Map::new();
            profiles.insert(name.to_owned(), one.clone());
            let file = serde_json::from_value(json!({"profiles": profiles})).unwrap();
            Config::merge(file, None, Fallback::Strict, Path::new("/tmp/config.json"))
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
            (json!({"reasoning_effort": "extreme"}), "InvalidJson"),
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
            (cost(json!({"unknown": 1})), "InvalidJson"),
            (cost(above(json!({"tokens": 0}))), "InvalidJson"),
            (cost(above(json!({"tokens": 1_000_000_001}))), "InvalidJson"),
            (cost(above(json!({"tokens": -1}))), "InvalidJson"),
            (cost(above(json!({"tokens": 1.5}))), "InvalidJson"),
            (
                cost(above(json!({"input_usd_per_million": -1.0}))),
                "InvalidConfig",
            ),
            (cost(above(json!({"above": {"tokens": 1}}))), "InvalidJson"),
            (
                cost(json!({"above": {"tokens": 1, "input_usd_per_million": 1.0}})),
                "InvalidJson",
            ),
            (
                json!({"cost": {"input_usd_per_million": 1.0}}),
                "InvalidJson",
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
            (json!({"max_tokens": 0}), "InvalidJson"),
            (json!({"max_tokens": 4_294_967_296u64}), "InvalidJson"),
            (json!({"context_tokens": 0}), "InvalidJson"),
            (json!({"context_tokens": 1_000_000_001u64}), "InvalidJson"),
            (json!({"command_output_bytes": 1023}), "InvalidJson"),
            (json!({"command_output_bytes": 1_048_577}), "InvalidJson"),
            (json!({"media": ["audio/wav"]}), "InvalidJson"),
            (
                json!({"media": ["image/png", "image/png"]}),
                "InvalidConfig",
            ),
            (json!({"cache_ttl": "1h"}), "InvalidConfig"),
            (json!({"cache_ttl": "2h"}), "InvalidJson"),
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
        let mut file = profile(json!({}));
        file["retry_base_ms"] = 100.into();
        file["retry_max_ms"] = 50.into();
        assert_eq!(error(file), "InvalidConfig");
    }

    #[test]
    fn an_output_cap_is_any_positive_whole_number() {
        let cfg = config(profile(json!({"max_tokens": 384_000}))).unwrap();
        assert_eq!(cfg.profile.max_tokens, Some(Int(384_000)));
        assert_eq!(error(profile(json!({"max_tokens": 0}))), "InvalidJson");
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
        assert_eq!(cfg.profile.reasoning_effort, Some(Effort::High));
        assert_eq!(
            cfg.set_effort(Effort::Max).unwrap_err().name(),
            "InvalidEffort"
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
            "allow_http_credentials": true,
            "policy": {"shell": {"git status": "allow", "'my tool'": "ask"}},
        }))
        .unwrap();
        assert_eq!(cfg.name, "https");
        assert!(cfg.file.allow_http);
        assert!(cfg.file.allow_http_credentials);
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
        let file = serde_json::from_value(file).unwrap();
        let cfg = Config::merge(
            file,
            Some("a"),
            Fallback::Strict,
            Path::new("/tmp/config.json"),
        )
        .unwrap();
        assert_eq!(cfg.profile.api_key_command.as_deref(), Some("printenv KEY"));
    }

    #[test]
    fn switches_default_on_and_can_be_turned_off() {
        // (command_descriptions, notify) for the given file fields.
        let switches = |fields: Value| {
            let mut file = profile(json!({}));
            file.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let file = config(file).unwrap().file;
            (file.command_descriptions, file.notify)
        };
        assert_eq!(switches(json!({})), (true, true));
        assert_eq!(
            switches(json!({"command_descriptions": false})),
            (false, true)
        );
        assert_eq!(
            switches(json!({"command_descriptions": true})),
            (true, true)
        );
        assert_eq!(switches(json!({"notify": false})), (true, false));
        assert_eq!(switches(json!({"notify": true})), (true, true));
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
    fn transport_needs_no_profile() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("config.json");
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
    fn explicit_cwd_is_relative_to_the_file() {
        let mut file = profile(json!({"context_tokens": 200_000, "compact_threshold": 150_000}));
        file["cwd"] = json!(".");
        let cfg = config(file.clone()).unwrap();
        assert_eq!(cfg.profile.context_tokens, Some(Int(200_000)));
        assert_eq!(cfg.cwd, Path::new("/tmp"));
        file["cwd"] = json!("");
        assert_eq!(error(file), "InvalidConfig");
    }

    #[test]
    fn the_environment_is_an_argv_whose_program_must_exist() {
        let argv = |cfg: Config| {
            let environment = cfg.file.environment;
            (environment.program, environment.args)
        };
        let default = argv(config(profile(json!({}))).unwrap());
        assert_eq!(default, ("/bin/bash".into(), vec!["-c".to_owned()]));
        // A profile's wins; a program without a slash is left for PATH.
        let mut file = profile(json!({"environment": ["ssh", "-T", "box"]}));
        file["environment"] = json!(["/bin/sh", "-c"]);
        let ssh = argv(config(file).unwrap());
        assert_eq!(ssh, ("ssh".into(), vec!["-T".to_owned(), "box".to_owned()]));
        // One with a slash is relative to the file, and must be there.
        let missing = profile(json!({"environment": ["./missing"]}));
        assert_eq!(error(missing), "InvalidEnvironment");
        for bad in [json!([]), json!([""]), json!(["/bin/sh", "a\0b"])] {
            assert_eq!(error(profile(json!({"environment": bad}))), "InvalidJson");
        }
        // `shell` is gone, in the file or a profile, and says what replaced it.
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("config.json");
        for file in [
            json!({"shell": "/bin/sh", "profiles": {}}),
            profile(json!({"shell": "/bin/sh"})),
        ] {
            std::fs::write(&path, file.to_string()).unwrap();
            let error = Config::load(&path, None).err().unwrap();
            assert_eq!(error.name(), "RemovedField");
            assert!(error.report(false).contains("replaced by: environment"));
        }
        // So are `allow` and `deny`, whose word prefixes the policy's
        // regexes replace; a prefix moved as is would allow too much.
        for file in [
            profile(json!({"allow": ["git status"]})),
            json!({"deny": ["rm"], "profiles": {}}),
        ] {
            std::fs::write(&path, file.to_string()).unwrap();
            let error = Config::load(&path, None).err().unwrap();
            assert_eq!(error.name(), "RemovedField");
            let report = error.report(false);
            assert!(report.contains("replaced by: policy"), "{report}");
            assert!(report.contains("safe argument class"), "{report}");
        }
        // A server's `allow` points at the policy's `mcp` rules instead.
        let server = json!({"mcp_servers": {"a": {"command": ["x"], "allow": ["read"]}}});
        std::fs::write(&path, server.to_string()).unwrap();
        let error = Config::load(&path, None).err().unwrap();
        assert_eq!(error.name(), "RemovedField");
        let report = error.report(false);
        assert!(report.contains("replaced by: policy.mcp"), "{report}");
        assert!(!report.contains("safe argument class"), "{report}");
    }

    #[test]
    fn a_missing_program_names_sh_unless_the_config_set_it() {
        let tmp = crate::test_support::tempdir();
        let bash = tmp.path().join("bash");
        let error = check_program(&bash, false).unwrap_err();
        assert_eq!(error.name(), "InvalidEnvironment");
        let report = error.report(false);
        assert!(report.ends_with(r#"set: "environment": ["/bin/sh", "-c"]"#));
        let named = check_program(&bash, true).unwrap_err();
        assert!(named.report(false).ends_with("in: field `environment`"));
        // A program with no slash is left for PATH to find.
        assert!(check_program(Path::new("ssh"), false).is_ok());
    }

    #[test]
    fn xdg_paths_win_over_home_and_relative_values_are_ignored() {
        let path = |p: &str| Some(PathBuf::from(p));
        let paths = Paths::from(path("/xdg/config"), path("relative"), path("/home/t")).unwrap();
        assert_eq!(paths.config, Path::new("/xdg/config/lh/config.json"));
        assert_eq!(
            paths.sessions,
            Path::new("/home/t/.local/state/lh/sessions")
        );
        assert_eq!(paths.auth, Path::new("/home/t/.local/state/lh/chatgpt"));
        let paths = Paths::from(None, None, path("/home/t")).unwrap();
        assert_eq!(paths.config, Path::new("/home/t/.config/lh/config.json"));
        assert!(Paths::from(None, None, path("relative")).is_err());
        assert!(Paths::from(path("/c"), None, None).is_err());
    }

    #[test]
    fn a_config_under_the_old_name_still_loads() {
        let tmp = crate::test_support::tempdir();
        let old = tmp.path().join("config/harness");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("config.json"), b"{}").unwrap();
        let given = || {
            (
                Some(tmp.path().join("config")),
                Some(tmp.path().join("state")),
            )
        };
        let (config, state) = given();
        assert_eq!(
            Paths::from(config, state, None).unwrap().config,
            old.join("config.json")
        );
        // The new directory wins as soon as it holds the same file.
        let new = tmp.path().join("config/lh");
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(new.join("config.json"), b"{}").unwrap();
        let (config, state) = given();
        assert_eq!(
            Paths::from(config, state, None).unwrap().config,
            new.join("config.json")
        );
        // Sessions and the remembered profile fall back the same way.
        let sessions = tmp.path().join("state/harness/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let (config, state) = given();
        assert_eq!(Paths::from(config, state, None).unwrap().sessions, sessions);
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
        assert_eq!(colors.accent, Color::Default);
        assert_eq!(
            config(profile(json!({}))).unwrap().file.colors,
            Colors::default()
        );
        for bad in [
            json!(256),
            json!(-1),
            json!("#12345"),
            json!("#12345g"),
            json!("red"),
        ] {
            let mut file = profile(json!({}));
            file["colors"] = json!({ "accent": bad });
            assert_eq!(error(file), "InvalidJson", "{bad}");
        }
        let mut file = profile(json!({}));
        file["colors"] = json!({"red": 1});
        assert_eq!(error(file), "InvalidJson");
    }

    #[test]
    fn a_mistake_names_the_file_and_quotes_its_line() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("config.json");
        let shown = crate::error::home(&path);
        for (body, reason) in [
            ("\"version\": 1", "unknown field `version`"),
            (
                "\"retry_max\": 17",
                "integer `17`, expected a whole number in 0..=16",
            ),
            ("\"profiles\": {}, \"profiles\": {}", "duplicate key"),
            // The old name of `secondary` is no alias.
            (
                "\"profiles\": {\"a\": {\"colors\": {\"gray\": 8}}}",
                "unknown field `gray`",
            ),
        ] {
            std::fs::write(&path, format!("// old format\n{{\n  {body}\n}}\n")).unwrap();
            let error = Config::load(&path, None).err().unwrap();
            assert_eq!(error.name(), "InvalidJson");
            let report = error.report(false);
            let head = report.lines().next().unwrap();
            assert!(head.starts_with("InvalidJson: ") && head.contains(reason));
            assert!(report.contains(&format!("\n  path: {shown}\n  line: 3, column ")));
            assert!(
                report.contains(&format!("\n  3 |   {body}\n    |   ")),
                "{report}"
            );
        }
    }

    #[test]
    fn mcp_servers_are_checked_as_the_file_loads() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("config.json");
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
            assert_eq!(error.name(), "InvalidJson");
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
            assert_eq!(error.name(), "InvalidJson");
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
    fn a_bad_rule_or_missing_directory_names_where() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("config.json");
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
        file["cwd"] = json!("gone");
        std::fs::write(&path, file.to_string()).unwrap();
        let error = Config::load(&path, None).err().unwrap();
        assert_eq!(error.name(), "InvalidDirectory");
        let gone = crate::error::home(&tmp.path().join("gone"));
        let lines = format!("\n  path: {gone}\n  in: field `cwd` of {shown}");
        assert!(error.report(false).ends_with(&lines), "{error}");
        assert!(
            error
                .facts()
                .contains(&crate::error::Fact::Os(libc::ENOENT))
        );
    }
}
