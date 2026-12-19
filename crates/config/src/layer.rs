//! Resolved configuration value types and their bounded validators.
use lh_core::{
    argv::{Argv, InputMode},
    conversation::{server_named, tool_named},
    error::{Error, Result},
    json::Int,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

/// The starter `lh config default` prints; never a layer of defaults.
pub const DEFAULT: &str = include_str!("config.yaml");
/// One shell of a profile: the name of its tool, what its commands run
/// through, and where and how they run. The host runs them; this is what
/// the file says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellSpec {
    pub name: String,
    /// What each command runs through: the command is its last argument,
    /// unless `input` says its stdin.
    pub command: Argv,
    /// The directory its commands run in: a host path, or `$target`.
    pub cwd: Option<String>,
    /// What the shell runs on: text, or `$PWD` for where lh itself runs.
    pub target: Option<String>,
    pub input: InputMode,
    /// Variables its commands get besides lh's own.
    pub env: BTreeMap<String, String>,
    /// The file that replaces the tool's own description.
    pub description: Option<PathBuf>,
    /// The deadline of a call that names none (`0` for no limit).
    pub timeout_s: Int<0, { lh_core::conversation::TIMEOUT_LIMIT }>,
    /// The longest timeout a call may ask for (`0` for no limit).
    pub max_timeout_s: Int<0, { lh_core::conversation::TIMEOUT_LIMIT }>,
    /// The output a call's model reads at most.
    pub output_bytes: Int<1024, 1_048_576>,
}
impl ShellSpec {
    /// The shell of a profile that names none: `/bin/sh -c`, in the
    /// directory the session began in.
    pub fn default_shell() -> Self {
        let command = Argv::try_from(vec!["/bin/sh".to_owned(), "-c".to_owned()])
            .expect("a launcher every session can keep");

        Self {
            name: lh_core::argv::SHELL_NAME.into(),
            command,
            cwd: Some("$target".into()),
            target: Some("$PWD".into()),
            input: InputMode::Arg,
            env: BTreeMap::new(),
            description: None,
            timeout_s: Int::of::<{ lh_core::argv::SHELL_TIMEOUT_S }>(),
            max_timeout_s: Int::of::<{ lh_core::conversation::TIMEOUT_LIMIT }>(),
            output_bytes: Int::of::<{ lh_core::argv::SHELL_OUTPUT_BYTES }>(),
        }
    }
}
/// Opt-in per-tool-result status footer (off by default).
/// Renders `template` with harness metrics, runs `command` with metrics JSON
/// on stdin, or both.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MeterSpec {
    pub template: Option<String>,
    pub command: Option<Argv>,
    pub timeout_s: Int<1, 30>,
    pub max_bytes: Int<64, 4096>,
}

/// A host directory the person sends files of; the model reads it too
/// unless it is private.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    pub dir: PathBuf,
    pub private: bool,
}
/// The files that replace tools' own descriptions, each optional: a
/// shell's is its record's `description`. lh adds the facts it knows, such
/// as limits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolDescriptions {
    pub mcp: Option<PathBuf>,
    pub agent: Option<PathBuf>,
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
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "McpWire")]
pub struct McpServer {
    pub transport: McpTransport,
    pub timeout_s: Option<Int<1, { lh_core::conversation::TIMEOUT_LIMIT }>>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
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
pub(crate) struct McpWire {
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
                mcp_url(&url, allow_http).map_err(|error| error.field("url"))?;
                let headers = wire.headers.unwrap_or_default();
                mcp_headers(&headers).map_err(|error| error.field("headers"))?;
                if wire.credential_command.is_some() && wire.oauth.is_some()
                    || (wire.credential_command.is_some() || wire.oauth.is_some())
                        && headers
                            .keys()
                            .any(|n| n.eq_ignore_ascii_case("authorization"))
                {
                    return Err(Error::new("InvalidMcpServer"));
                }
                if let Some(oauth) = &wire.oauth {
                    mcp_oauth_url(&oauth.issuer).map_err(|error| error.field("oauth"))?;
                    if oauth.client_id.as_ref().is_some_and(|id| {
                        id.is_empty()
                            || id.len() > 4096
                            || id.contains("://")
                            || !id.bytes().all(|b| (33..127).contains(&b))
                    }) || oauth.scopes.len() > 32
                        || oauth.scopes.iter().any(|s| !mcp_scope(s))
                    {
                        return Err(Error::new("InvalidMcpOAuth").field("oauth"));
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
    static_headers(
        headers,
        "InvalidMcpHeaders",
        &[
            "mcp-protocol-version",
            "mcp-method",
            "mcp-name",
            "mcp-session-id",
        ],
    )
}
/// Static provider headers cannot replace HTTP framing or the headers the wire
/// sets itself: authentication, wire version, dialect routing and ChatGPT's own.
pub fn provider_headers(headers: &BTreeMap<String, String>) -> Result<()> {
    static_headers(
        headers,
        "InvalidProviderHeaders",
        &[
            "authorization",
            "x-api-key",
            "x-goog-api-key",
            "anthropic-version",
            "x-opencode-session",
            "session-id",
            "x-codex-turn-state",
            "originator",
            "chatgpt-account-id",
        ],
    )
}
fn static_headers(
    headers: &BTreeMap<String, String>,
    error: &'static str,
    reserved: &[&str],
) -> Result<()> {
    let invalid = || Error::new(error);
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
        ) || lower.starts_with("x-forwarded-")
            || reserved.contains(&lower.as_str())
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

    pub(crate) fn matches(&self, tool: &str) -> bool {
        match self.0.strip_suffix('*') {
            Some(start) => tool.starts_with(start),
            None => tool == self.0,
        }
    }
}
/// One resolved server and tool pattern selected by a profile.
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

#[cfg(test)]
#[path = "tests/mcp.rs"]
mod mcp_tests;
