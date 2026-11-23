//! Lazy MCP servers over supervised stdio or bounded Streamable HTTP.
//! Both use the same per-server RPC owner, catalog and exact raw results.
mod catalog;
mod credentials;
mod describe;
mod dialect;
mod guard;
mod http;
mod oauth;
pub mod raw;
mod routing;
mod rpc;
mod stdio;
mod store;
#[cfg(test)]
#[path = "mcp/tests/mod.rs"]
mod tests;

use describe::Render;
use rpc::stopped;

use crate::{
    NAME,
    cancel::{self, Flag},
    clock::Clock,
    executor,
    file::{self, Directory, Open},
};
use lh_core::{
    conversation::{OUTPUT_LIMIT, tool_named},
    text,
};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::File,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Stdio as ProcessStdio},
    sync::{
        Arc, Mutex, PoisonError,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};

/// The protocol version lh asks for, then the older ones it takes.
pub(crate) const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// Lines in a row lh skips before it calls the stream broken.
const NOISE_LIMIT: usize = 8;
/// Lines waiting each way. A server that sends more than lh takes waits
/// on its stdout; lines to one that does not read its stdin are dropped.
/// Small, as each line read may be a whole message: at most four of them,
/// 64 MiB, wait per server.
const QUEUE: usize = 4;
/// How long stopped servers get to exit before KILL.
const GRACE: Duration = Duration::from_millis(200);

/// How a server starts: its program and arguments, its whole environment,
/// and the directory its stderr log goes to; without one, as for
/// `lh mcp tools`, its stderr is lh's. It runs in lh's own directory.
pub struct Launch<'a> {
    pub program: &'a Path,
    pub args: &'a [String],
    pub environment: Vec<(OsString, OsString)>,
    /// Where it runs: the config's directory, else lh's.
    pub directory: Option<&'a Path>,
    pub logs: Option<&'a Directory>,
}
/// What a running server was started with: other settings start it again.
#[derive(Debug, PartialEq, Eq)]
enum Settings {
    Stdio(
        PathBuf,
        Vec<String>,
        Vec<(OsString, OsString)>,
        Option<PathBuf>,
    ),
    Http(lh_config::layer::RemoteMcp),
}
/// A destination whose transport is built only on first use.
#[derive(Clone, Copy)]
pub enum Target<'a> {
    Stdio(&'a Launch<'a>),
    Http(&'a lh_config::layer::RemoteMcp),
}
impl<'a> From<&'a Launch<'a>> for Target<'a> {
    fn from(launch: &'a Launch<'a>) -> Self {
        Self::Stdio(launch)
    }
}
impl<'a> From<&'a lh_config::layer::RemoteMcp> for Target<'a> {
    fn from(remote: &'a lh_config::layer::RemoteMcp) -> Self {
        Self::Http(remote)
    }
}
impl Target<'_> {
    fn settings(self) -> Settings {
        match self {
            Self::Stdio(launch) => launch.settings(),
            Self::Http(remote) => Settings::Http(remote.clone()),
        }
    }

    fn start(
        self,
        name: &str,
        until: Until<'_>,
        clock: &Clock,
        context: Option<&credentials::Context>,
    ) -> Result<Server, Failure> {
        match self {
            Self::Stdio(launch) => Server::start(name, launch, until, clock),
            Self::Http(remote) => Server::remote(remote, name, context, until, clock),
        }
    }
}
impl Launch<'_> {
    fn settings(&self) -> Settings {
        Settings::Stdio(
            self.program.into(),
            self.args.into(),
            // Where it runs decides, not the terminal's own variables.
            (self.environment.iter())
                .filter(|(name, _)| !crate::executor::volatile(name))
                .cloned()
                .collect(),
            self.directory.map(Path::to_path_buf),
        )
    }
}
/// The log of server `name`'s stderr, in the session directory.
pub fn log(name: &str) -> String {
    format!("mcp-{name}.log")
}

/// One tool, as its server lists it.
#[derive(Debug)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub output_schema: Option<Value>,
    /// Its schema was too large to keep, so lh cannot show or check it.
    pub schema_dropped: bool,
}
/// A server's tools, and how many its size limits left out.
#[derive(Debug)]
pub struct Catalog {
    pub tools: Arc<[Tool]>,
    pub dropped: usize,
}

/// Why a request got no answer.
#[derive(Debug, PartialEq)]
pub enum Failure {
    Timeout,
    Cancelled,
    /// It answered with a line past the output limit: the first
    /// `OUTPUT_LIMIT` bytes of it, and the rest skipped.
    Oversized(Vec<u8>),
    /// The server did not start, broke the protocol, or exited; in words.
    Failed(String),
    /// Explicit pre-tool dialect mismatch, not inferred from its presentation.
    Incompatible(Incompatibility),
}

#[derive(Debug, PartialEq)]
pub enum Incompatibility {
    UnknownMethod,
    Http(u16),
    Version,
}
impl Incompatibility {
    pub fn message(&self) -> String {
        match self {
            Self::UnknownMethod => "MCP: RPC error -32601".into(),
            Self::Http(status) => format!("MCP: HTTP status {status}; not replayed"),
            Self::Version => "MCP: no supported dialect".into(),
        }
    }
}

/// A deadline and cancellation flag for one operation.
pub type Until<'a> = (Instant, &'a Flag);

/// One server's wire: whole JSON-RPC messages out and in. Knows pipes, not tools.
pub(crate) trait Transport: Send {
    fn send(&mut self, message: &[u8], until: Until<'_>) -> Result<(), Failure>;
    fn receive(&mut self, until: Until<'_>) -> Result<Vec<u8>, Failure>;
    fn close(&mut self);
}

/// Stable cryptographic identity for same-principal OAuth token rotation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    pub binding: String,
    pub issuer: String,
    pub client_id: String,
}

pub(crate) type Headers = Vec<(String, String)>;

/// What proves us to one server. Knows credentials, not messages.
pub(crate) trait Credentials: Send {
    fn headers(&mut self, until: Until<'_>) -> Result<Headers, Failure>;
    fn refused(&mut self, challenge: &str);
    fn identity(&self) -> Option<Identity> {
        None
    }
    fn acquire(&mut self, until: Until<'_>) -> Result<(Headers, Option<Identity>), Failure> {
        let headers = self.headers(until)?;
        Ok((headers, self.identity()))
    }
}

/// The lazy servers owned by one host, serialized individually, never across I/O.
pub struct Servers {
    clock: Clock,
    context: Option<credentials::Context>,
    running: Mutex<BTreeMap<String, Arc<Mutex<Option<Server>>>>>,
}

struct Server {
    launch: Settings,
    transport: Option<Box<dyn Transport>>,
    clock: Clock,
    next: u64,
    raw_reply: Option<Box<serde_json::value::RawValue>>,
    tools: Option<Arc<Catalog>>,
    changed: bool,
    healthy: bool,
    #[cfg(test)]
    stdio: Option<Arc<Mutex<stdio::Stdio>>>,
}
/// The legacy runtime's model view of a result.
pub fn content(result: &Value) -> (String, bool) {
    describe::content(result)
}
/// The model-facing tool catalog.
pub fn listing<'a>(tools: impl IntoIterator<Item = &'a Tool>, dropped: usize) -> String {
    describe::listing(tools, dropped)
}
/// One tool's description and schemas.
pub fn describe(tool: &Tool) -> String {
    describe::describe(tool)
}

/// Explicit profile-scoped sign-in. The caller owns the private interactive output.
pub fn login(
    config: &crate::config::Config,
    name: &str,
    clock: &Clock,
    until: Until<'_>,
    out: &mut dyn Write,
) -> lh_core::error::Result<()> {
    let remote = credential_target(config, name)?;
    credentials::login(
        remote,
        &credentials::Context::from_config(config),
        name,
        clock,
        until,
        out,
    )
}
/// Explicit logout writes a tombstone; it never asks a command-based vault to run.
pub fn logout(
    config: &crate::config::Config,
    name: &str,
    clock: &Clock,
    until: Until<'_>,
) -> lh_core::error::Result<()> {
    let remote = credential_target(config, name)?;
    credentials::logout(
        remote,
        &credentials::Context::from_config(config),
        name,
        clock,
        until,
    )
}
fn credential_target<'a>(
    config: &'a crate::config::Config,
    name: &str,
) -> lh_core::error::Result<&'a lh_config::layer::RemoteMcp> {
    use lh_config::layer::McpTransport;
    use lh_core::error::Error;
    if !config.profile.servers().contains(&name) {
        return Err(Error::new("UnknownServer"));
    }
    match config.profile.mcp_servers.get(name).map(|s| &s.transport) {
        Some(McpTransport::Http(remote)) if remote.oauth.is_some() => Ok(remote),
        _ => Err(Error::new("McpOAuthNotConfigured")),
    }
}
