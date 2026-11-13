//! MCP servers over stdio: one JSON-RPC message per line, each server in its
//! own process group, started on first use and stopped with lh. lh only uses
//! tools: it lists them and calls one. It answers a server's `ping` and
//! refuses any other request, and answers a batch's requests in one batch.
pub mod raw;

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
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex, PoisonError,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};

/// The protocol version lh asks for, then the older ones it takes.
pub const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// Pages of one tool list, and tools in it.
const PAGE_LIMIT: usize = 64;
const TOOL_LIMIT: usize = 1024;
/// Bytes lh keeps of one tool's description, one tool's schema, and a whole
/// catalog: past them it cuts, drops and says so, instead of failing.
const DESCRIPTION_LIMIT: usize = 8 * 1024;
const SCHEMA_LIMIT: usize = 256 * 1024;
const CATALOG_LIMIT: usize = 4 * 1024 * 1024;
/// Lines in a row lh skips before it calls the stream broken.
const NOISE_LIMIT: usize = 8;
/// How lh skips the rest of a line past the output limit: in pieces this
/// big, at most this many, so a runaway stream still ends.
const DRAIN_LIMIT: usize = 64 * 1024;
const DRAIN_PAGES: usize = 1024;
/// Bytes of a server's stderr its log keeps.
const LOG_LIMIT: u64 = 1024 * 1024;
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
type Settings = (
    PathBuf,
    Vec<String>,
    Vec<(OsString, OsString)>,
    Option<PathBuf>,
);
impl Launch<'_> {
    fn settings(&self) -> Settings {
        (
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
}

/// The servers one lh process started, by name. Dropped, it stops them
/// together.
pub struct Servers {
    clock: Clock,
    running: Mutex<BTreeMap<String, Server>>,
}
impl Servers {
    pub fn new(clock: Clock) -> Self {
        Self {
            clock,
            running: Mutex::default(),
        }
    }
    /// Runtime cleanup only: callers have retired these sets before this
    /// worker takes their maps. Stop all maps in one existing grace period,
    /// outside every map lock; later Arc destructors have no processes left.
    pub fn stop_batch(sets: &[Arc<Self>], clock: &Clock) {
        let mut maps: Vec<_> = sets
            .iter()
            .map(|servers| {
                std::mem::take(
                    &mut *servers
                        .running
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner),
                )
            })
            .collect();
        stop(maps.iter_mut().flat_map(|map| map.values_mut()), clock);
    }
    /// The tools of server `name`, started as `launch` says unless it runs:
    /// as listed before, unless `fresh` or none were.
    pub fn tools(
        &self,
        name: &str,
        launch: &Launch,
        fresh: bool,
        until: (Instant, &Flag),
    ) -> Result<Arc<Catalog>, Failure> {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(stop) = stopped(&self.clock, until) {
            return Err(stop);
        }
        let server = self.ready(&mut running, name, launch, until)?;
        let cached = match fresh {
            true => None,
            false => server.tools.clone(),
        };
        let catalog = match cached {
            Some(catalog) => catalog,
            None => {
                let catalog = Arc::new(server.list(until)?);
                // A notice that came while the pages were read is not lost:
                // the catalog is not kept, so the next use lists again.
                if !server.changed {
                    server.tools = Some(Arc::clone(&catalog));
                }
                catalog
            }
        };
        if let Some(stop) = stopped(&self.clock, until) {
            return Err(stop);
        }
        Ok(catalog)
    }
    pub fn call(
        &self,
        name: &str,
        launch: &Launch,
        (tool, arguments): (&str, &Map<String, Value>),
        until: (Instant, &Flag),
    ) -> Result<Value, Failure> {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        let server = self.ready(&mut running, name, launch, until)?;
        let params = json!({"name": tool, "arguments": arguments});
        server.request("tools/call", params, until)
    }
    /// Server `name`, running; one that died, or was configured otherwise,
    /// starts again. One that dies after this check fails the request: lh
    /// cannot tell whether the request reached it, and runs no tool twice.
    fn ready<'a>(
        &self,
        running: &'a mut BTreeMap<String, Server>,
        name: &str,
        launch: &Launch,
        until: (Instant, &Flag),
    ) -> Result<&'a mut Server, Failure> {
        if let Some(server) = running.get_mut(name) {
            server.read();
            if !server.alive() || server.launch != launch.settings() {
                running.remove(name);
            }
        }
        if !running.contains_key(name) {
            let server = Server::start(name, launch, until, &self.clock)?;
            running.insert(name.into(), server);
        }
        Ok(running.get_mut(name).expect("started"))
    }
}
impl Drop for Servers {
    fn drop(&mut self) {
        let running = (self.running.get_mut()).unwrap_or_else(PoisonError::into_inner);
        stop(running.values_mut(), &self.clock);
    }
}

/// What the reader thread passes on.
enum Incoming {
    /// The messages of one line: one, or a batch of them.
    Messages {
        messages: Vec<Map<String, Value>>,
        batch: bool,
        raw: Vec<(Value, Box<serde_json::value::RawValue>)>,
    },
    /// A line that is not a JSON-RPC message: noted, skipped.
    Noise(String),
    /// A line past the output limit: its first `OUTPUT_LIMIT` bytes, the
    /// rest of the line skipped, and the `id` they name when it is among
    /// them, so a stale answer is not taken for the one waited for.
    Oversized { id: Option<Value>, bytes: Vec<u8> },
    /// The server broke the protocol; in words. Nothing follows.
    Broken(String),
}
enum Queue {
    Sent,
    Full(Vec<u8>),
    Closed,
}
enum Lifecycle {
    Running {
        child: Child,
        writer: Option<SyncSender<Vec<u8>>>,
    },
    /// Output closed or the leader exited; the child may still be unreaped.
    Broken {
        child: Child,
    },
    Exited {
        status: Option<ExitStatus>,
    },
}
struct Server {
    name: String,
    launch: Settings,
    state: Lifecycle,
    /// Dropped when the writer thread exits, so a line it took never reached
    /// the child.
    written: Receiver<()>,
    incoming: Receiver<Incoming>,
    next: u64,
    raw_reply: Option<Box<serde_json::value::RawValue>>,
    tools: Option<Arc<Catalog>>,
    /// Lines it sent that were not messages, for the next failure to name.
    noise: Vec<String>,
    /// A notice said the list changed while its pages were being read.
    changed: bool,
    /// Its stderr goes to its log in the session directory.
    logged: bool,
    stderr_done: Option<Receiver<io::Result<()>>>,
    stderr_error: Option<String>,
    clock: Clock,
}
impl Server {
    fn start(
        name: &str,
        launch: &Launch,
        until: (Instant, &Flag),
        clock: &Clock,
    ) -> Result<Self, Failure> {
        if let Some(stop) = stopped(clock, until) {
            return Err(stop);
        }
        let log_file = launch
            .logs
            .map(|logs| {
                logs.file(&log(name), Open::Either).map_err(|error| {
                    Failure::Failed(format!(
                        "could not open its stderr log {}: {error}",
                        log(name)
                    ))
                })
            })
            .transpose()?;
        let mut command = Command::new(launch.program);
        command
            .args(launch.args)
            .env_clear()
            .envs(launch.environment.iter().cloned())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(match launch.logs {
                Some(_) => Stdio::piped(),
                None => Stdio::inherit(),
            })
            .process_group(0);
        if let Some(directory) = launch.directory {
            command.current_dir(directory);
        }
        let (sender, incoming) = mpsc::sync_channel(QUEUE);
        let (writer, lines) = mpsc::sync_channel(QUEUE);
        let (written_tx, written) = mpsc::sync_channel(1);
        // Own the child before any helper can fail. Every partial start then
        // follows the same group cleanup and reap path as an initialized one.
        let child = command.spawn().map_err(|error| {
            Failure::Failed(format!(
                "{} did not start: {error}",
                launch.program.display()
            ))
        })?;
        let mut server = Self {
            name: name.into(),
            launch: launch.settings(),
            state: Lifecycle::Running {
                child,
                writer: Some(writer),
            },
            written,
            incoming,
            next: 0,
            raw_reply: None,
            tools: None,
            noise: Vec::new(),
            changed: false,
            logged: log_file.is_some(),
            stderr_done: None,
            stderr_error: None,
            clock: clock.clone(),
        };
        let (stdin, stdout, stderr) = {
            let Lifecycle::Running { child, .. } = &mut server.state else {
                unreachable!("started")
            };
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        };
        let (stdin, stdout) = (stdin.expect("piped stdin"), stdout.expect("piped stdout"));
        if let (Some(log), Some(stderr)) = (log_file, stderr) {
            let (done, drained) = mpsc::channel();
            server.stderr_done = Some(drained);
            server.helper("stderr", move || {
                let _ = done.send(keep(stderr, Some(log)));
            })?;
        }
        server.helper("reader", move || read(stdout, &sender))?;
        server.helper("writer", move || write(stdin, &lines, written_tx))?;
        let params = json!({
            "protocolVersion": VERSIONS[0],
            "capabilities": {},
            "clientInfo": {"name": NAME, "version": env!("CARGO_PKG_VERSION")},
        });
        // An answer lh cannot read whole is no start: it is stopped with
        // the rest of a partial start, and reported as the server's own
        // fault rather than as a kept output, so nothing says it still runs.
        let reply =
            server
                .request("initialize", params, until)
                .map_err(|failure| match failure {
                    Failure::Oversized(_) => Failure::Failed(format!(
                        "its answer to initialize was past the {} MiB lh keeps",
                        OUTPUT_LIMIT / (1024 * 1024)
                    )),
                    failure => failure,
                })?;
        let version = reply.get("protocolVersion").and_then(Value::as_str);
        if !version.is_some_and(|version| VERSIONS.contains(&version)) {
            let version = version.map_or("no version".into(), |v| {
                format!("{:?}", text::prefix(v, 64))
            });
            return Err(Failure::Failed(format!(
                "it speaks MCP {version}; lh speaks {}",
                VERSIONS.join(", ")
            )));
        }
        server.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        Ok(server)
    }
    /// Start one named I/O helper while this server already owns cleanup.
    fn helper(&self, role: &str, task: impl FnOnce() + Send + 'static) -> Result<(), Failure> {
        let failed = |error: std::io::Error| {
            Failure::Failed(format!("could not start its {role} helper: {error}"))
        };
        #[cfg(test)]
        if tests::helper_failure(role, self.child().expect("unreaped").id() as libc::pid_t) {
            return Err(failed(std::io::Error::other(
                "synthetic thread-start failure",
            )));
        }
        thread::Builder::new()
            .name(format!("mcp-{}-{role}", self.name))
            .spawn(task)
            .map(|_| ())
            .map_err(failed)
    }
    /// Every page of the tool list, without tools whose names lh cannot
    /// pass on, and within the bytes lh keeps: a description past its limit
    /// is cut, a schema past its limit is dropped, and a catalog past its
    /// limit stops growing. The catalog says how many it left out.
    fn list(&mut self, until: (Instant, &Flag)) -> Result<Catalog, Failure> {
        self.changed = false;
        let (mut tools, mut cursor) = (Vec::new(), None);
        let (mut kept, mut listed, mut dropped) = (0usize, 0usize, 0usize);
        for _ in 0..PAGE_LIMIT {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let mut reply = self.request("tools/list", params, until)?;
            let Some(page) = reply.get_mut("tools").and_then(Value::as_array_mut) else {
                return Err(Failure::Failed("its tool list has no tools array".into()));
            };
            for tool in std::mem::take(page) {
                let Value::Object(mut tool) = tool else {
                    continue;
                };
                let Some(Value::String(name)) = tool.remove("name") else {
                    continue;
                };
                if !tool_named(&name) {
                    continue;
                }
                listed += 1;
                let description = match tool.remove("description") {
                    Some(Value::String(description)) => cut(description, DESCRIPTION_LIMIT),
                    _ => String::new(),
                };
                let (input_schema, schema_dropped) =
                    match tool.remove("inputSchema").unwrap_or_else(|| json!({})) {
                        schema if size(&schema) <= SCHEMA_LIMIT => (schema, false),
                        _ => (json!({}), true),
                    };
                let output_schema =
                    (tool.remove("outputSchema")).filter(|schema| size(schema) <= SCHEMA_LIMIT);
                retain(
                    &mut tools,
                    (&mut kept, &mut dropped),
                    Tool {
                        name,
                        description,
                        input_schema,
                        output_schema,
                        schema_dropped,
                    },
                );
            }
            if listed > TOOL_LIMIT {
                return Err(Failure::Failed(format!(
                    "it lists more than {TOOL_LIMIT} tools"
                )));
            }
            cursor = reply
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if cursor.is_none() {
                return Ok(Catalog {
                    tools: tools.into(),
                    dropped,
                });
            }
        }
        Err(Failure::Failed(format!(
            "its tool list passed {PAGE_LIMIT} pages"
        )))
    }
    /// Sends request `method` and waits for its answer, until the deadline
    /// or the flag; then tells the server lh stopped waiting. One past them
    /// is not sent.
    fn request(
        &mut self,
        method: &str,
        params: Value,
        until: (Instant, &Flag),
    ) -> Result<Value, Failure> {
        if let Some(stop) = stopped(&self.clock, until) {
            return Err(stop);
        }
        self.raw_reply = None;
        self.next += 1;
        let id = Value::from(self.next);
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let mut unsent = Some(line(&request));
        loop {
            // A writer that exited after taking a line never delivered it;
            // the request is over now, not at the deadline.
            if self.written.try_recv() == Err(TryRecvError::Disconnected) {
                return Err(self.died("it stopped reading its input"));
            }
            // The queue may still hold answers to a server that only now
            // reads again: the request waits for room, not dropped.
            if let Some(line) = unsent.take() {
                match self.queue(line) {
                    Queue::Sent => {}
                    Queue::Full(line) => unsent = Some(line),
                    Queue::Closed => return Err(self.died("it stopped reading its input")),
                }
            }
            let answer = match self.incoming.recv_timeout(Duration::from_millis(5)) {
                Ok(Incoming::Messages {
                    messages,
                    batch,
                    raw,
                }) => {
                    self.raw_reply = raw
                        .into_iter()
                        .find(|(asked, _)| asked == &id)
                        .map(|(_, result)| result);
                    self.answer(messages, batch, Some(&id))
                }
                Ok(Incoming::Noise(why)) => {
                    self.note_noise(why);
                    None
                }
                // An answer to a request lh gave up on: not this one's.
                // It falls through to the deadline check below, as every
                // other line does, so a server that keeps sending them
                // cannot keep this request waiting past its deadline.
                Ok(Incoming::Oversized {
                    id: Some(stale), ..
                }) if stale != id => None,
                Ok(Incoming::Oversized { bytes, .. }) => return Err(Failure::Oversized(bytes)),
                Ok(Incoming::Broken(why)) => return Err(self.died(&why)),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(self.died("it exited before it answered"));
                }
                Err(RecvTimeoutError::Timeout) => None,
            };
            let Some(stop) = stopped(&self.clock, until) else {
                if let Some(message) = answer {
                    return reply(message);
                }
                continue;
            };
            match (&stop, method) {
                // A server half started is not used again.
                (Failure::Cancelled, "initialize") => self.broke(),
                // A cancel keeps it, so it is told: the tool may still run.
                (Failure::Cancelled, _) => {
                    let params = json!({"requestId": id, "reason": "cancelled by the user"});
                    self.send(json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": params}));
                }
                // A timeout stops it, and a server about to be killed cannot
                // act on a notice: sending one would only race the kill. The
                // tool may still be running, and lh cannot tell, so stopping
                // the server is the only way a retry cannot run it twice.
                _ => {
                    self.stop();
                }
            }
            return Err(stop);
        }
    }
    /// Answers the server's requests among `messages`: `ping`, and "method
    /// not found" for anything else, in one batch if they came in one.
    /// Notifications and stray replies need nothing. Returns the reply to
    /// request `id`, if it is among them.
    fn answer(
        &mut self,
        messages: Vec<Map<String, Value>>,
        batch: bool,
        id: Option<&Value>,
    ) -> Option<Map<String, Value>> {
        let (mut answers, mut found) = (Vec::new(), None);
        // Whatever came before was noise, and a message that arrives says
        // the stream is well again: only the last few are kept, for a
        // failure that happens before the next message.
        self.noise.clear();
        for message in messages {
            // The list changed: the next use lists again, so a tool its
            // server withdrew stops being described and called.
            if message.get("method").and_then(Value::as_str)
                == Some("notifications/tools/list_changed")
            {
                self.tools = None;
                self.changed = true;
            }
            let Some(method) = message.get("method") else {
                if found.is_none() && id.is_some() && message.get("id") == id {
                    found = Some(message);
                }
                continue;
            };
            let Some(asked) = message.get("id") else {
                continue;
            };
            answers.push(match method.as_str() {
                Some("ping") => json!({"jsonrpc": "2.0", "id": asked, "result": {}}),
                _ => {
                    json!({"jsonrpc": "2.0", "id": asked, "error": {"code": -32601, "message": "Method not found"}})
                }
            });
        }
        match batch {
            true if !answers.is_empty() => self.send(Value::Array(answers)),
            true => {}
            false => answers.into_iter().for_each(|answer| self.send(answer)),
        }
        found
    }
    /// Handles what came in between uses, at most what the queue holds, and
    /// notes a server that died: one whose output closed, or whose leader
    /// exited, whatever it sent before.
    fn read(&mut self) {
        for _ in 0..QUEUE {
            match self.incoming.try_recv() {
                Ok(Incoming::Messages {
                    messages, batch, ..
                }) => {
                    self.answer(messages, batch, None);
                }
                Ok(Incoming::Noise(why)) => self.note_noise(why),
                Ok(Incoming::Oversized { .. }) => {}
                Ok(Incoming::Broken(_)) | Err(TryRecvError::Disconnected) => {
                    self.broke();
                    return;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        let pid = self.child().map(|child| child.id() as libc::pid_t);
        if pid.is_some_and(|pid| executor::exited(pid).unwrap_or(false)) {
            self.broke();
        }
    }
    /// Whether its output closed; what came meanwhile is dropped, at most
    /// what the queue holds.
    fn closed(&self) -> bool {
        for _ in 0..QUEUE {
            match self.incoming.try_recv() {
                Ok(_) => {}
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => return true,
            }
        }
        false
    }
    /// Sends an answer or notification, dropped if the queue is full: a
    /// server that stops reading gets nothing more.
    fn send(&self, message: Value) {
        let _ = self.queue(line(&message));
    }
    /// Queues `line` for the writer thread; gives it back if the queue is
    /// full. A closed stdin is not a send: the line never left.
    fn queue(&self, line: Vec<u8>) -> Queue {
        let Lifecycle::Running {
            writer: Some(writer),
            ..
        } = &self.state
        else {
            return Queue::Closed;
        };
        match writer.try_send(line) {
            Ok(()) => Queue::Sent,
            Err(TrySendError::Full(line)) => Queue::Full(line),
            Err(TrySendError::Disconnected(_)) => Queue::Closed,
        }
    }
    /// Keeps the last `NOISE_LIMIT` lines that were not messages, for the
    /// next failure to name.
    fn note_noise(&mut self, why: String) {
        self.noise.push(why);
        if self.noise.len() > NOISE_LIMIT {
            self.noise.remove(0);
        }
    }
    /// Stops a server that broke or exited; why, with how it exited and
    /// where its stderr is.
    fn died(&mut self, why: &str) -> Failure {
        let exit = self.stop().map_or(String::new(), |exit| match exit.code() {
            Some(code) => format!(" (exit {code})"),
            None => " (killed)".into(),
        });
        // One noise line is named, unless it is the reason already: a banner
        // says nothing about a failure after a message arrived.
        let noise = match self.noise.pop() {
            Some(noise) if !why.contains(noise.as_str()) => format!("; it also sent {noise}"),
            _ => String::new(),
        };
        self.noise.clear();
        let capture = self
            .stderr_error
            .as_ref()
            .map(|error| format!("; stderr capture failed: {error}"))
            .unwrap_or_default();
        Failure::Failed(match self.logged {
            true => format!(
                "{why}{exit}{noise}{capture}; its stderr is in {} in the session directory",
                log(&self.name)
            ),
            false => format!("{why}{exit}{noise}"),
        })
    }
    /// A cleanup guard, shared across the stopped batch, not a protocol deadline.
    fn drain_stderr(&mut self, clock: &Clock, deadline: Instant) {
        let Some(done) = self.stderr_done.take() else {
            return;
        };
        let result = done.recv_timeout(deadline.saturating_duration_since(clock.now()));
        self.stderr_error = match result {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error.to_string()),
            Err(RecvTimeoutError::Timeout) => {
                Some("did not drain before the cleanup deadline".into())
            }
            Err(RecvTimeoutError::Disconnected) => Some("its capture helper stopped".into()),
        };
    }
    /// Stops it alone; how it exited.
    fn stop(&mut self) -> Option<ExitStatus> {
        let clock = self.clock.clone();
        stop([&mut *self], &clock);
        self.exit()
    }
    fn alive(&self) -> bool {
        matches!(self.state, Lifecycle::Running { .. })
    }
    fn close_stdin(&mut self) {
        if let Lifecycle::Running { writer, .. } = &mut self.state {
            *writer = None;
        }
    }
    fn child(&self) -> Option<&Child> {
        match &self.state {
            Lifecycle::Running { child, .. } => Some(child),
            Lifecycle::Broken { child } => Some(child),
            Lifecycle::Exited { .. } => None,
        }
    }
    fn exit(&self) -> Option<ExitStatus> {
        match &self.state {
            Lifecycle::Running { .. } | Lifecycle::Broken { .. } => None,
            Lifecycle::Exited { status } => *status,
        }
    }
    fn take_child(&mut self) -> Option<Child> {
        let old = std::mem::replace(&mut self.state, Lifecycle::Exited { status: None });
        match old {
            Lifecycle::Running { child, .. } => Some(child),
            Lifecycle::Broken { child } => Some(child),
            Lifecycle::Exited { .. } => None,
        }
    }
    fn broke(&mut self) {
        let old = std::mem::replace(&mut self.state, Lifecycle::Exited { status: None });
        if let Lifecycle::Running { child, .. } = old {
            self.state = Lifecycle::Broken { child };
        } else {
            self.state = old;
        }
    }
}
/// Why lh stops: the flag is set, or the deadline passed.
fn stopped(clock: &Clock, (deadline, flag): (Instant, &Flag)) -> Option<Failure> {
    if cancel::check(flag).is_err() {
        Some(Failure::Cancelled)
    } else if clock.now() >= deadline {
        Some(Failure::Timeout)
    } else {
        None
    }
}
/// Stops `servers` together: closes each one's stdin and TERMs its group,
/// waits one grace period in all for their output to close, KILLs each
/// group and exact leader, then reaps each leader. Until reap, each leader
/// reserves its original group's ID even if it moved; stopping again only
/// says how it exited. The grace sleeps on the clock, so a test clock passes
/// it at once.
fn stop<'a>(servers: impl IntoIterator<Item = &'a mut Server>, clock: &Clock) {
    let mut servers: Vec<_> = servers.into_iter().collect();
    let mut running: Vec<_> = servers
        .iter_mut()
        .map(|server| &mut **server)
        .filter(|server| server.child().is_some())
        .collect();
    let pid = |server: &Server| server.child().expect("unreaped").id() as libc::pid_t;
    for server in &mut running {
        server.close_stdin();
        // SAFETY: the unreaped leader keeps this process group ours.
        unsafe {
            libc::kill(-pid(server), libc::SIGTERM);
            libc::kill(-pid(server), libc::SIGCONT);
        }
    }
    let grace = clock.now() + GRACE;
    // Each is drained every time, so none waits on a full pipe.
    while running.iter().filter(|server| !server.closed()).count() > 0 && clock.now() < grace {
        let _ = clock.sleep(&Flag::new(false), Duration::from_millis(5));
    }
    for server in running {
        let pid = pid(server);
        // SAFETY: as above; the leader is still unreaped.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
        let mut child = server.take_child().expect("unreaped");
        // The unreaped leader can leave its original group; kill that exact
        // child too, never whichever group it joined.
        let _ = child.kill();
        server.state = Lifecycle::Exited {
            status: child.wait().ok(),
        };
    }
    // This bounds scheduling and I/O cleanup, even when the protocol clock is frozen.
    let cleanup = Clock::default();
    let deadline = cleanup.now() + GRACE;
    for server in servers {
        server.drain_stderr(&cleanup, deadline);
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

fn line(message: &Value) -> Vec<u8> {
    let mut line = message.to_string().into_bytes();
    line.push(b'\n');
    line
}
fn reply(mut message: Map<String, Value>) -> Result<Value, Failure> {
    if let Some(error) = message.remove("error") {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
        let words = error.get("message").and_then(Value::as_str).unwrap_or("");
        let words = text::prefix(words, 1024);
        return Err(Failure::Failed(format!(
            "it answered error {code}: {words}"
        )));
    }
    match message.remove("result") {
        Some(result @ Value::Object(_)) => Ok(result),
        _ => Err(Failure::Failed("it answered without a result".into())),
    }
}
/// Passes on what each line of `stdout` is: its messages, one or a batch, a
/// line that is no message, an oversized one kept short, or why the stream
/// broke, until it ends or lh stops taking them.
fn read(stdout: impl Read, sender: &SyncSender<Incoming>) {
    let mut reader = BufReader::new(stdout);
    let mut noise = 0usize;
    loop {
        let Ok(line) = file::line(&mut reader, OUTPUT_LIMIT + 1) else {
            return;
        };
        if line.is_empty() {
            return;
        }
        let message = line.strip_suffix(b"\n").unwrap_or(&line);
        if message.len() > OUTPUT_LIMIT {
            let most = OUTPUT_LIMIT / (1024 * 1024);
            let prefix = message[..OUTPUT_LIMIT].to_vec();
            // The rest of the line is skipped, so the next one still reads.
            let why = match drain(&mut reader) {
                Some(true) => None,
                Some(false) => Some(format!(
                    "it sent a message past {most} MiB that never ended"
                )),
                None => Some(format!(
                    "it sent a message past {most} MiB that did not end in {} MiB",
                    DRAIN_LIMIT * DRAIN_PAGES / (1024 * 1024)
                )),
            };
            if let Some(why) = why {
                let _ = sender.send(Incoming::Broken(why));
                return;
            }
            let id = oversized_id(&prefix);
            if sender
                .send(Incoming::Oversized { id, bytes: prefix })
                .is_err()
            {
                return;
            }
            continue;
        }
        if message.trim_ascii().is_empty() {
            continue;
        }
        let object = |value| match value {
            Value::Object(message) => Some(message),
            _ => None,
        };
        let parsed = match serde_json::from_slice(message) {
            Ok(Value::Array(batch)) if !batch.is_empty() => (batch.into_iter())
                .map(object)
                .collect::<Option<_>>()
                .map(|messages| (messages, true)),
            Ok(value) => object(value).map(|message| (vec![message], false)),
            Err(_) => None,
        };
        match parsed {
            Some((messages, batch)) => {
                noise = 0;
                if sender
                    .send(Incoming::Messages {
                        messages,
                        batch,
                        raw: raw::replies(message),
                    })
                    .is_err()
                {
                    return;
                }
            }
            None => {
                // A banner or a stray print is not a broken stream: skip it,
                // up to a limit, then say the stream is broken.
                noise += 1;
                let why = "a line that is not a JSON-RPC message";
                if noise > NOISE_LIMIT {
                    let _ =
                        sender.send(Incoming::Broken(format!("it sent {why}, {noise} in a row")));
                    return;
                }
                if sender.send(Incoming::Noise(why.into())).is_err() {
                    return;
                }
            }
        }
    }
}
/// The `id` an oversized message names, from the part kept: the first `"id"`
/// key and the value it holds. `None` when the kept prefix does not hold it
/// whole, as a batch's member or a line cut inside a string or an object; a
/// number cut short still reads, as one smaller than it was. A server that
/// writes a result field named `id` before the message's own makes lh read
/// the wrong one: an answer naming another id is skipped, so the cost is a
/// deadline. One that names none is taken for this request's, because a
/// line cut short cannot be told apart from a batch's last member.
fn oversized_id(prefix: &[u8]) -> Option<Value> {
    let at = prefix.windows(4).position(|window| window == b"\"id\"")?;
    let rest = (prefix[at + 4..]).trim_ascii_start();
    let rest = rest.strip_prefix(b":")?;
    let rest = rest.trim_ascii_start();
    (serde_json::Deserializer::from_slice(rest).into_iter::<Value>())
        .next()?
        .ok()
}
/// Skips the rest of a line past the output limit: `Some(true)` when the
/// line ended, `Some(false)` when the output did before it, and `None` when
/// it did not end within `DRAIN_PAGES` pieces.
fn drain(reader: &mut impl BufRead) -> Option<bool> {
    for _ in 0..DRAIN_PAGES {
        let rest = file::line(reader, DRAIN_LIMIT).ok()?;
        if rest.is_empty() {
            return Some(false);
        }
        if rest.last() == Some(&b'\n') {
            return Some(true);
        }
    }
    None
}
/// Writes each line to the server's stdin, until it stops reading or lh
/// closes it.
fn write(mut stdin: ChildStdin, lines: &Receiver<Vec<u8>>, _written: SyncSender<()>) {
    for line in lines {
        if stdin.write_all(&line).and_then(|()| stdin.flush()).is_err() {
            return;
        }
    }
}
/// Copies the server's stderr to the end of its log, which stays under
/// `LOG_LIMIT` bytes: a full log starts over, so it always ends with the
/// newest stderr, the reason for the latest exit. Without a log, stderr is
/// read and dropped, so the server never blocks.
fn keep(mut stderr: impl Read, log: Option<File>) -> io::Result<()> {
    let mut failure = None;
    let mut log = log.and_then(|mut log| match log.seek(SeekFrom::End(0)) {
        Ok(size) => Some((log, size)),
        Err(error) => {
            failure = Some(error);
            None
        }
    });
    let mut bytes = [0u8; 8192];
    loop {
        let count = match stderr.read(&mut bytes) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                failure = Some(error);
                break;
            }
        };
        let Some((file, size)) = &mut log else {
            continue;
        };
        let written = (|| {
            if *size + count as u64 > LOG_LIMIT {
                *size = 0;
                file.set_len(0)?;
                file.rewind()?;
            }
            file.write_all(&bytes[..count])?;
            *size += count as u64;
            io::Result::Ok(())
        })();
        if let Err(error) = written {
            failure = Some(error);
            log = None;
        }
    }
    if let Some((file, _)) = log {
        file::sync(&file)?;
    }
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// One bounded rendering buffer for result text and pretty-printed schemas.
/// Keep at most four bytes past capture's limit: enough to retain
/// its exact byte prefix and let capture report OutputLimit, without building
/// the rest of a pretty-printed value or a second joined output string.
#[derive(Default)]
struct Render {
    bytes: Vec<u8>,
}
impl Render {
    fn text(&mut self, text: &str) {
        let _ = self.write_all(text.as_bytes());
    }
    fn pretty(&mut self, value: &Value) {
        let _ = serde_json::to_writer_pretty(self, value);
    }
    fn full(&self) -> bool {
        self.bytes.len() > OUTPUT_LIMIT
    }
    fn finish(mut self) -> String {
        // Every source is UTF-8; only clipping the last write can split it.
        // Four extra bytes ensure a whole overflow character remains even
        // when a later character was split at the buffer's end.
        if let Err(error) = std::str::from_utf8(&self.bytes) {
            self.bytes.truncate(error.valid_up_to());
        }
        String::from_utf8(self.bytes).expect("rendered UTF-8")
    }
}
impl Write for Render {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let room = (OUTPUT_LIMIT + 4) - self.bytes.len();
        let count = bytes.len().min(room);
        if count == 0 && !bytes.is_empty() {
            return Err(io::Error::other("MCP output limit"));
        }
        self.bytes.extend_from_slice(&bytes[..count]);
        Ok(count)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn text_part(part: &Value) -> Option<&str> {
    match (part.get("type").and_then(Value::as_str), part.get("text")) {
        (Some("text"), Some(Value::String(text))) => Some(text),
        _ => None,
    }
}

/// The text a `tools/call` result reads as, and whether it is an error: its
/// text parts, else its structured content as JSON, then one line naming
/// each other part. Only capture's prefix and up to four extra bytes are owned.
pub fn content(result: &Value) -> (String, bool) {
    let error = result.get("isError") == Some(&Value::Bool(true));
    let parts = result.get("content").and_then(Value::as_array);
    let mut out = Render::default();
    let mut first = true;
    for text in parts.into_iter().flatten().filter_map(text_part) {
        if !first {
            out.text("\n");
        }
        first = false;
        out.text(text);
        if out.full() {
            return (out.finish(), error);
        }
    }
    if first && let Some(structured) = result.get("structuredContent") {
        out.pretty(structured);
        first = false;
    }
    for part in parts
        .into_iter()
        .flatten()
        .filter(|part| text_part(part).is_none())
    {
        if out.full() {
            break;
        }
        if !first {
            out.text("\n");
        }
        first = false;
        out.text(&named(part));
    }
    (out.finish(), error)
}
/// One line naming a part lh does not pass on: its kind, URI, type, size.
fn named(part: &Value) -> String {
    let kind = part.get("type").and_then(Value::as_str);
    let kind = kind.filter(|kind| tool_named(kind)).unwrap_or("unknown");
    // An embedded resource holds its fields one level down.
    let fields = part.get("resource").unwrap_or(part);
    let field = |name| fields.get(name).and_then(Value::as_str);
    let mut facts = Vec::new();
    if let Some(uri) = field("uri") {
        facts.push(text::prefix(uri, 256).to_owned());
    }
    if let Some(mime) = field("mimeType") {
        facts.push(text::prefix(mime, 128).to_owned());
    }
    let size = match (field("data").or(field("blob")), field("text")) {
        (Some(base64), _) => Some(base64.trim_end_matches('=').len() * 3 / 4),
        (None, Some(text)) => Some(text.len()),
        _ => fields
            .get("size")
            .and_then(Value::as_u64)
            .map(|s| s as usize),
    };
    if let Some(size) = size {
        facts.push(format!("{size} bytes"));
    }
    match facts.is_empty() {
        true => format!("[{kind}, not shown]"),
        false => format!("[{kind}, not shown: {}]", facts.join(", ")),
    }
}
/// A tool list as the model reads it: each name and its description's
/// first line, then how many its size limits left out.
pub fn listing<'a>(tools: impl IntoIterator<Item = &'a Tool>, dropped: usize) -> String {
    let line = |tool: &Tool| match tool.description.lines().next().map(str::trim) {
        Some(first) if !first.is_empty() => {
            format!("{}: {}\n", tool.name, text::prefix(first, 512))
        }
        _ => format!("{}\n", tool.name),
    };
    let mut text: String = tools.into_iter().map(line).collect();
    if dropped > 0 {
        let (word, verb) = match dropped {
            1 => ("tool", "was"),
            _ => ("tools", "were"),
        };
        text += &format!("… {dropped} more {word} {verb} too large to keep\n");
    }
    match text.is_empty() {
        true => "the server lists no tools\n".into(),
        false => text,
    }
}
/// One tool as the model reads it: its description, its input as one line,
/// and its output's type name when the schema names one.
pub fn describe(tool: &Tool) -> String {
    let mut out = Render::default();
    out.text(&tool.name);
    out.text("\n");
    if !tool.description.is_empty() {
        out.text(tool.description.trim_end());
        out.text("\n");
    }
    out.text("\ninput: ");
    match (tool.schema_dropped, signature(&tool.input_schema)) {
        (true, _) => out.text("too large to show: give the arguments as the server expects"),
        (false, Some(line)) => out.text(&line),
        // A schema one line cannot show is written out whole and minified,
        // never prettified: the model reads the shortest true form.
        (false, None) => {
            let _ = serde_json::to_writer(&mut out, &tool.input_schema);
        }
    }
    out.text("\n");
    if !out.full()
        && let Some(kind) = tool.output_schema.as_ref().and_then(|schema| match schema {
            Value::Object(schema) if !uses(schema) => schema.get("type")?.as_str(),
            _ => None,
        })
    {
        out.text(&format!("\noutput: {kind}\n"));
    }
    out.finish()
}
/// A schema as one line: `{ query: string, limit?: number } closed`. `None`
/// when it is not a plain object, or uses what one line cannot show.
fn signature(schema: &Value) -> Option<String> {
    let Value::Object(schema) = schema else {
        return None;
    };
    if uses(schema) || !object(schema) {
        return None;
    }
    let required: BTreeSet<&str> = (schema.get("required").and_then(Value::as_array))
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut fields = Vec::new();
    for (name, field) in (schema.get("properties").and_then(Value::as_object))
        .into_iter()
        .flatten()
    {
        let mark = match required.contains(name.as_str()) {
            true => "",
            false => "?",
        };
        fields.push(format!("{name}{mark}: {}", kind(field)?));
    }
    let mut out = format!("{{{}}}", fields.join(", "));
    if schema.get("additionalProperties") == Some(&Value::Bool(false)) {
        out.push_str(" closed");
    }
    Some(out)
}
/// Whether `schema` could describe an object: its `type` is absent, `object`,
/// or `object` with `null`. Another type beside `object` is not: its form
/// would be a lie about the one a signature cannot show.
fn object(schema: &Map<String, Value>) -> bool {
    let names = match schema.get("type") {
        None => return true,
        Some(Value::String(kind)) => return kind == "object",
        Some(Value::Array(kinds)) => (kinds.iter())
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>(),
        Some(_) => None,
    };
    (names).is_some_and(|names| {
        names.contains(&"object") && (names.iter()).all(|name| matches!(*name, "object" | "null"))
    })
}
/// The type of one field, as one line; `None` when one line cannot say it.
fn kind(schema: &Value) -> Option<String> {
    let Value::Object(schema) = schema else {
        return None;
    };
    if uses(schema) {
        return None;
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        let shown = (values.iter())
            .take(6)
            .map(|value| serde_json::to_string(value).ok())
            .collect::<Option<Vec<_>>>()?;
        return Some(match values.len() > 6 {
            true => format!("{} | …", shown.join(" | ")),
            false => shown.join(" | "),
        });
    }
    if let Some(value) = schema.get("const") {
        return serde_json::to_string(value).ok();
    }
    let types = match schema.get("type")? {
        Value::String(one) => vec![one.as_str()],
        Value::Array(many) => (many.iter())
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()?,
        _ => return None,
    };
    let shown = match types.as_slice() {
        ["array"] => format!("{}[]", kind(schema.get("items")?)?),
        ["object"] => "{ … }".into(),
        types => (types.iter())
            .map(|name| name.to_string())
            .collect::<Vec<_>>()
            .join(" | "),
    };
    // A format narrows a scalar further, as `string(date-time)`. An array or
    // an object has its shape already: a format there is no one-line fact.
    let format = schema.get("format").and_then(Value::as_str);
    let plain = !types.iter().any(|name| matches!(*name, "array" | "object"));
    Some(match (format, plain) {
        (Some(format), true) => format!("{shown}({format})"),
        _ => shown,
    })
}
/// Whether `schema` uses a construct one line cannot show.
fn uses(schema: &Map<String, Value>) -> bool {
    const UNSPOKEN: [&str; 10] = [
        "$ref",
        "anyOf",
        "oneOf",
        "allOf",
        "if",
        "then",
        "else",
        "not",
        "patternProperties",
        "$defs",
    ];
    (schema.keys()).any(|key| UNSPOKEN.contains(&key.as_str()))
}
/// Adds `tool` to `catalog` when the catalog has room for it, and counts it
/// as dropped otherwise: a server cannot make lh keep a catalog without end.
fn retain(catalog: &mut Vec<Tool>, (kept, dropped): (&mut usize, &mut usize), tool: Tool) {
    let bytes = tool.description.len()
        + size(&tool.input_schema)
        + tool.output_schema.as_ref().map_or(0, size);
    if *kept + bytes > CATALOG_LIMIT {
        *dropped += 1;
        return;
    }
    *kept += bytes;
    catalog.push(tool);
}
/// `text`, cut at a character boundary before `limit` bytes, with `…` saying
/// so: at most `limit` bytes and the three the mark takes.
fn cut(mut text: String, limit: usize) -> String {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push('…');
    text
}
/// How many bytes `schema` takes written out, without writing it out.
fn size(schema: &Value) -> usize {
    struct Count(usize);
    impl Write for Count {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    let _ = serde_json::to_writer(&mut count, schema);
    count.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_testkit::{TempDir, joined, mcp_command, mcp_server, tempdir, until};
    use std::{
        fs,
        io::Cursor,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    #[test]
    fn a_server_restarts_for_its_directory_not_the_terminals_own_variables() {
        let launch = |pwd: &str, directory: &'static str| {
            let environment = [("PWD", pwd), ("TERM_SESSION_ID", pwd), ("PATH", "/bin")];
            let environment = environment.map(|(name, value)| (name.into(), value.into()));
            let directory = Some(Path::new(directory));
            let program = Path::new("/bin/server");
            let environment = environment.into();
            Launch {
                program,
                args: &[],
                environment,
                directory,
                logs: None,
            }
            .settings()
        };
        assert_eq!(launch("/a", "/a"), launch("/a/.", "/a"));
        assert_ne!(launch("/a", "/a"), launch("/a", "/b"));
    }

    /// The fake server, when a test runs this binary as one.
    #[test]
    fn server() {
        mcp_server();
    }

    struct Fixture {
        dir: TempDir,
        logs: Directory,
        command: Vec<String>,
        clock: Clock,
        servers: Servers,
    }
    fn fixture(version: &str) -> Fixture {
        let dir = tempdir();
        let clock = dir.path().join("clock");
        let received = dir.path().join("received");
        let command = mcp_command("mcp::tests::server", &received, &clock, version);
        let clock = Clock::test(Some(clock));
        let logs = Directory::open(dir.path()).unwrap();
        Fixture {
            logs,
            dir,
            command,
            servers: Servers::new(clock.clone()),
            clock,
        }
    }
    const ECHO: &str = r#"{"a":[1]}"#;
    impl Fixture {
        fn launch(&self) -> Launch<'_> {
            Launch {
                program: Path::new(&self.command[0]),
                args: &self.command[1..],
                environment: std::env::vars_os().collect(),
                directory: None,
                logs: Some(&self.logs),
            }
        }
        /// The launch with the extra variables `vars`.
        fn with(&self, vars: &[(&str, &str)]) -> Launch<'_> {
            let mut launch = self.launch();
            launch
                .environment
                .extend(vars.iter().map(|(n, v)| (n.into(), v.into())));
            launch
        }
        fn until(&self) -> Instant {
            self.clock.now() + Duration::from_secs(60)
        }
        fn tools_in(
            &self,
            launch: &Launch,
            fresh: bool,
            until: (Instant, &Flag),
        ) -> Result<Arc<Catalog>, Failure> {
            (self.servers).tools("fake", launch, fresh, until)
        }
        fn tools(&self) -> Result<Arc<Catalog>, Failure> {
            self.tools_in(&self.launch(), true, (self.until(), &Flag::new(false)))
        }
        /// How many tools the server lists as `PAGES,TOOLS` of them.
        fn listed(&self, list: &str) -> Result<usize, Failure> {
            let launch = self.with(&[("LH_TEST_MCP_LIST", list)]);
            let tools = self.tools_in(&launch, true, (self.until(), &Flag::new(false)));
            tools.map(|catalog| catalog.tools.len())
        }
        fn call_with(&self, tool: &str, flag: &Flag) -> Result<Value, Failure> {
            let arguments = json!({"a": [1]});
            let arguments = arguments.as_object().unwrap();
            let until = (self.until(), flag);
            (self.servers).call("fake", &self.launch(), (tool, arguments), until)
        }
        fn call(&self, tool: &str) -> Result<(String, bool), Failure> {
            self.call_with(tool, &Flag::new(false))
                .map(|result| content(&result))
        }
        /// The text of `tool` called without arguments, on `launch`.
        fn call_in(&self, launch: &Launch, tool: &str) -> Result<(String, bool), Failure> {
            let (arguments, flag) = (Map::new(), Flag::new(false));
            let until = (self.until(), &flag);
            let call = (self.servers).call("fake", launch, (tool, &arguments), until);
            call.map(|result| content(&result))
        }
        /// The text of `tool` called without arguments on server `name`.
        fn run(&self, name: &str, launch: &Launch, tool: &str) -> String {
            let (arguments, flag) = (Map::new(), Flag::new(false));
            let call = (self.servers).call(name, launch, (tool, &arguments), (self.until(), &flag));
            content(&call.unwrap()).0
        }
        /// Each message the server read, in order.
        fn received(&self) -> Vec<Value> {
            lh_testkit::records(&self.dir.path().join("received"))
        }
        fn methods(&self) -> Vec<String> {
            let received = self.received().into_iter();
            received
                .map(|m| m["method"].as_str().unwrap_or("").into())
                .collect()
        }
        fn count(&self, method: &str) -> usize {
            self.methods().iter().filter(|m| *m == method).count()
        }
    }

    thread_local! {
        static HELPER_FAILURE: std::cell::Cell<Option<(&'static str, Option<libc::pid_t>)>> = const {
            std::cell::Cell::new(None)
        };
    }
    pub(super) fn helper_failure(role: &str, pid: libc::pid_t) -> bool {
        HELPER_FAILURE.with(|failure| match failure.get() {
            Some((wanted, None)) if role == wanted => {
                failure.set(Some((wanted, Some(pid))));
                true
            }
            _ => false,
        })
    }

    #[test]
    fn failed_helper_start_reaps_the_guarded_server() {
        for role in ["stderr", "reader", "writer"] {
            let fake = fixture("2025-06-18");
            HELPER_FAILURE.with(|failure| failure.set(Some((role, None))));
            let Err(Failure::Failed(why)) = fake.tools() else {
                panic!("the helper must fail normally")
            };
            assert!(
                why.contains(&format!("could not start its {role} helper")),
                "{why}"
            );
            let pid = HELPER_FAILURE.with(|failure| failure.take().unwrap().1.unwrap());
            let mut status = 0;
            // SAFETY: a nonblocking wait for this test's already-cleaned child.
            let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            let error = std::io::Error::last_os_error();
            assert_eq!(waited, -1);
            assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
            assert!(fake.servers.running.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn failed_initialization_kills_and_reaps_a_leader_that_joined_our_group() {
        use crate::executor::escaped_leader::Fixture;
        for cancelled in [false, true] {
            let fixture = Fixture::new();
            let command = fixture.command();
            let clock = fixture.clock.clone();
            let flag = Arc::new(Flag::new(false));
            let worker_flag = flag.clone();
            let worker = thread::spawn(move || {
                let args: Vec<_> = command
                    .get_args()
                    .map(|arg| arg.to_str().unwrap().to_owned())
                    .collect();
                let environment = command.get_envs();
                let launch = Launch {
                    program: Path::new(command.get_program()),
                    args: &args,
                    environment: environment
                        .map(|(n, v)| (n.to_owned(), v.unwrap().to_owned()))
                        .collect(),
                    directory: command.get_current_dir(),
                    logs: None,
                };
                let until = (clock.now() + Duration::from_secs(60), &*worker_flag);
                Server::start("escaped", &launch, until, &clock).err()
            });
            // `finish` asserts ECHILD: the production cleanup left no live
            // child behind, whether it cancelled or timed out.
            let failure = fixture.finish(worker, || match cancelled {
                true => flag.store(true, Ordering::Release),
                false => fixture.clock.advance(Duration::from_secs(60)),
            });
            let expected = if cancelled {
                Failure::Cancelled
            } else {
                Failure::Timeout
            };
            assert_eq!(failure, Some(expected));
        }
    }

    #[test]
    fn cached_catalogs_share_metadata_keep_fences_and_fresh_lists_replace_only_the_cache() {
        let fake = fixture("2025-06-18");
        let first = fake.tools().unwrap();
        let methods = fake.methods();
        let flag = Flag::new(false);
        let cached = fake
            .tools_in(&fake.launch(), false, (fake.until(), &flag))
            .unwrap();
        assert!(Arc::ptr_eq(&first, &cached));
        assert!(std::ptr::eq(
            &first.tools[2].input_schema,
            &cached.tools[2].input_schema
        ));
        assert_eq!(fake.methods(), methods, "cache reads must not list again");
        // A cached catalog does not bypass cancellation or deadlines.
        let cancelled = fake.tools_in(&fake.launch(), false, (fake.until(), &Flag::new(true)));
        assert_eq!(cancelled.err(), Some(Failure::Cancelled));
        let late = fake.tools_in(&fake.launch(), false, (fake.clock.now(), &flag));
        assert_eq!(late.err(), Some(Failure::Timeout));
        let fresh = fake.tools().unwrap();
        assert!(!Arc::ptr_eq(&first, &fresh));
        assert_eq!(first.tools[2].input_schema, fresh.tools[2].input_schema);
        assert_eq!(first.tools[2].output_schema, fresh.tools[2].output_schema);
        assert_eq!((fake.count("initialize"), fake.count("tools/list")), (1, 4));
    }

    #[test]
    fn a_tool_list_reply_at_its_deadline_is_not_success() {
        let fake = fixture("2025-06-18");
        let launch = fake.with(&[
            ("LH_TEST_MCP_LIST", "1,1"),
            ("LH_TEST_MCP_LIST_MS", "60000"),
        ]);
        let flag = Flag::new(false);
        let mut server =
            Server::start("fake", &launch, (fake.until(), &flag), &fake.clock).unwrap();
        // Exercise request admission itself, not the outer catalog fence.
        assert_eq!(
            server.list((fake.until(), &flag)).err(),
            Some(Failure::Timeout)
        );
    }

    #[test]
    fn a_server_lists_describes_and_calls_its_tools() {
        let fake = fixture("2025-06-18");
        let tools = fake.tools().unwrap();
        let tools = &tools.tools;
        let names: Vec<_> = tools.iter().map(|tool| tool.name.as_str()).collect();
        // Both pages, without the name lh cannot pass on.
        let all = [
            "echo",
            "fail",
            "structured",
            "parts",
            "crash",
            "slow",
            "ping",
            "env",
        ];
        assert_eq!(names, all);
        let listed = listing(tools.iter(), 0);
        assert!(listed.starts_with("echo: Gives its arguments back.\nfail: Fails.\nstructured\n"));
        assert_eq!(listing(&[], 0), "the server lists no tools\n");
        let described = describe(&tools[2]);
        assert!(
            described.starts_with("structured\n\ninput: {}"),
            "{described}"
        );
        assert!(described.contains("\noutput: object"), "{described}");
        assert!(!describe(&tools[0]).contains("\noutput:"));
        // Calls: text, an error, structured content, and other parts named.
        assert_eq!(fake.call("echo").unwrap(), (ECHO.into(), false));
        assert_eq!(fake.call("fail").unwrap(), ("it failed".into(), true));
        assert_eq!(fake.call("structured").unwrap().0, "{\n  \"n\": 1\n}");
        let parts =
            "see\n[image, not shown: image/png, 3 bytes]\n[resource_link, not shown: file:///x]";
        assert_eq!(fake.call("parts").unwrap().0, parts);
        let received = fake.received();
        let initialize = &received[0]["params"];
        assert_eq!(initialize["protocolVersion"], VERSIONS[0]);
        assert_eq!(initialize["clientInfo"]["name"], NAME);
        assert_eq!(received[1]["method"], "notifications/initialized");
        assert_eq!(received[3]["params"]["cursor"], "2");
        // One server served them all.
        assert_eq!(fake.count("initialize"), 1);
    }

    #[test]
    fn lh_answers_ping_and_refuses_other_requests() {
        let fake = fixture("2024-11-05");
        let (text, error) = fake.call("ping").unwrap();
        assert!(!error);
        let answers: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            answers[0],
            json!({"jsonrpc": "2.0", "id": "s1", "result": {}})
        );
        assert_eq!(answers[1]["id"], "s2");
        assert_eq!(answers[1]["error"]["code"], -32601);
    }

    #[test]
    fn a_server_that_exits_is_reaped_once_never_signalled_and_starts_again_on_next_use() {
        let fake = fixture("2025-03-26");
        let Err(Failure::Failed(why)) = fake.call("crash") else {
            panic!("the crash is a failure")
        };
        let expected = "it exited before it answered (exit 3); its stderr is in mcp-fake.log in the session directory";
        assert_eq!(why, expected);
        // Failure is not published until stderr has drained within the cleanup bound.
        let log = fake.dir.path().join("mcp-fake.log");
        let logged = || {
            fs::read_to_string(&log)
                .unwrap_or_default()
                .contains("crashing on purpose")
        };
        assert!(logged(), "stderr must already be in the log");
        // Reaped, it has no process left to signal, so dropping it, as
        // starting it again would, only says how it exited.
        let mut server = fake.servers.running.lock().unwrap().remove("fake").unwrap();
        assert!(server.child().is_none());
        assert_eq!(server.stop().and_then(|exit| exit.code()), Some(3));
        assert_eq!(server.stop().and_then(|exit| exit.code()), Some(3));
        assert_eq!(fake.call("echo").unwrap().0, ECHO);
        assert_eq!(fake.count("initialize"), 2);
    }

    #[test]
    fn a_server_that_floods_lh_waits_for_it_and_lh_goes_on() {
        let fake = fixture("2025-06-18");
        assert_eq!(fake.call("flood").unwrap().0, "flooded");
        assert_eq!(fake.call("echo").unwrap().0, ECHO);
        // lh answered every ping, but the server read none while it sent
        // them: the answers past what its stdin and the queue hold were
        // dropped, not kept.
        let answers = (fake.received().iter())
            .filter(|m| m["id"].as_str().is_some_and(|id| id.starts_with('f')))
            .count();
        assert!(answers > QUEUE && answers < 10_000, "{answers}");
    }

    #[test]
    fn a_server_that_exits_between_uses_starts_again_whatever_it_sent() {
        let fake = fixture("2025-06-18");
        assert_eq!(fake.call("burst").unwrap().0, "burst");
        // It exits with more waiting than lh takes between uses.
        let running = fake.servers.running.lock().unwrap();
        let pid = running["fake"].child().unwrap().id() as libc::pid_t;
        drop(running);
        assert!(until(|| executor::exited(pid).unwrap()), "it did not exit");
        assert_eq!(fake.call("echo").unwrap().0, ECHO);
        assert_eq!(fake.count("initialize"), 2);
    }

    #[test]
    fn lh_answers_a_batchs_requests_in_one_batch() {
        let fake = fixture("2025-06-18");
        // A batch of notifications gets no answer, so the first line the
        // server reads answers its batch of requests.
        let answers: Value = serde_json::from_str(&fake.call("batch").unwrap().0).unwrap();
        let unknown = json!({"code": -32601, "message": "Method not found"});
        let expected = json!([
            {"jsonrpc": "2.0", "id": "b1", "result": {}},
            {"jsonrpc": "2.0", "id": "b2", "error": unknown}
        ]);
        assert_eq!(answers, expected);
        // The batch that held the reply had a ping too: lh answered it.
        assert_eq!(fake.call("echo").unwrap().0, ECHO);
        let pong = json!([{"jsonrpc": "2.0", "id": "b3", "result": {}}]);
        assert!(fake.received().contains(&pong));
    }

    #[test]
    fn servers_that_ignore_term_stop_together_in_one_grace_period() {
        let fake = fixture("2025-06-18");
        for name in ["a", "b", "c", "d"] {
            assert_eq!(fake.run(name, &fake.launch(), "stubborn"), "stubborn");
        }
        // They keep their output open, so they wait out one grace period,
        // which the test clock passes at once.
        let started = fake.clock.now();
        drop(fake.servers);
        assert_eq!(fake.clock.since(started), GRACE);
    }

    #[test]
    fn retired_sets_batch_stop_once_without_advancing_the_model_clock() {
        let fake = fixture("2025-06-18");
        let sets = [
            Arc::new(Servers::new(fake.clock.clone())),
            Arc::new(Servers::new(fake.clock.clone())),
        ];
        let (flag, arguments) = (Flag::new(false), Map::new());
        for servers in &sets {
            for name in ["a", "b"] {
                let until = (fake.until(), &flag);
                let result = servers.call(name, &fake.launch(), ("stubborn", &arguments), until);
                assert_eq!(content(&result.unwrap()).0, "stubborn");
            }
        }
        let model_start = fake.clock.now();
        let lifecycle = Clock::test(None);
        let cleanup_start = lifecycle.now();
        Servers::stop_batch(&sets, &lifecycle);
        assert_eq!(lifecycle.since(cleanup_start), GRACE);
        assert_eq!(fake.clock.since(model_start), Duration::ZERO);
        assert!(
            sets.iter()
                .all(|servers| servers.running.lock().unwrap().is_empty())
        );
        Servers::stop_batch(&sets, &lifecycle);
        assert_eq!(
            lifecycle.since(cleanup_start),
            GRACE,
            "retired maps must not stop twice"
        );
    }

    #[test]
    fn a_tool_list_is_bounded_in_tools_and_pages() {
        let fake = fixture("2025-06-18");
        let failed = |why: &str| Err(Failure::Failed(why.into()));
        assert_eq!(fake.listed("64,16"), Ok(TOOL_LIMIT));
        assert_eq!(
            fake.listed("1,1025"),
            failed("it lists more than 1024 tools")
        );
        assert_eq!(fake.listed("65,1"), failed("its tool list passed 64 pages"));
        // The count is of the tools it listed, not of the ones lh kept: two
        // pages of 513 tools of 16 KiB (8.05 MiB each) keep fewer than 1024
        // in 4 MiB, and still count past the limit.
        let launch = fake.with(&[("LH_TEST_MCP_LIST", "2,513"), ("LH_TEST_MCP_FAT", "1")]);
        let listed = fake.tools_in(&launch, true, (fake.until(), &Flag::new(false)));
        assert_eq!(
            listed.err(),
            Some(Failure::Failed("it lists more than 1024 tools".into()))
        );
    }

    /// What the reader passes on from `bytes`: each message or batch, or
    /// why it broke.
    fn incoming(bytes: Vec<u8>) -> Vec<Result<Value, String>> {
        let (sender, receiver) = mpsc::sync_channel(QUEUE);
        thread::spawn(move || read(Cursor::new(bytes), &sender));
        (receiver.iter())
            .map(|incoming| match incoming {
                Incoming::Messages {
                    messages, batch, ..
                } => {
                    let mut messages = messages.into_iter().map(Value::Object);
                    match batch {
                        true => Ok(Value::Array(messages.collect())),
                        false => Ok(messages.next().unwrap()),
                    }
                }
                Incoming::Noise(why) => Err(why),
                Incoming::Oversized { .. } => Err("oversized".into()),
                Incoming::Broken(why) => Err(why),
            })
            .collect()
    }

    #[test]
    fn bounded_rendering_preserves_small_content_and_pretty_json() {
        let result = json!({
            "content": [
                {"type": "image", "mimeType": "image/png", "data": "YWJj"},
                {"type": "text", "text": "first"},
                {"type": "resource", "resource": {"uri": "test:resource", "text": "xy"}},
                {"type": "text", "text": "second"}
            ],
            "structuredContent": {"ignored": true},
            "isError": true
        });
        let text = "first\nsecond\n[image, not shown: image/png, 3 bytes]\n[resource, not shown: test:resource, 2 bytes]";
        assert_eq!(content(&result), (text.into(), true));
        let pretty = "{\n  \"n\": [\n    1,\n    2\n  ]\n}";
        assert_eq!(
            content(&json!({"structuredContent": {"n": [1, 2]}})),
            (pretty.into(), false)
        );
        let empty = json!({"content": [{"type": "text", "text": ""}], "structuredContent": {"ignored": true}});
        assert_eq!(content(&empty), (String::new(), false));
        assert_eq!(content(&json!({})), (String::new(), false));
        let tool = Tool {
            name: "example".into(),
            description: "One line.\nNext line. \n".into(),
            input_schema: json!({"type": "object"}),
            output_schema: Some(json!({"type": "string"})),
            schema_dropped: false,
        };
        let described = "example\nOne line.\nNext line.\n\ninput: {}\n\noutput: string\n";
        assert_eq!(describe(&tool), described);
    }

    /// What capturing `text` as a command's output saves into `saved`.
    fn captured(saved: &mut impl Write, text: &str) -> crate::executor::Run {
        use lh_core::conversation::Status;
        crate::executor::capture(saved, (Status::Exited, None, None), text.as_bytes(), 1024)
            .unwrap()
    }

    #[test]
    fn rendering_retains_exact_limits_and_utf8_overflow_evidence() {
        use lh_core::conversation::Status;
        // Literal boundary oracle, independent of the implementation's +4.
        let limit = 16 * 1024 * 1024;
        assert_eq!(OUTPUT_LIMIT, limit);
        for size in [limit - 1, limit, limit + 1] {
            let result = json!({"content": [{"type": "text", "text": "x".repeat(size)}]});
            let (text, error) = content(&result);
            assert!(!error);
            assert_eq!(text.len(), size);
            let run = captured(&mut io::sink(), &text);
            assert_eq!(run.total, size.min(limit));
            let status = if size > limit {
                Status::Limit
            } else {
                Status::Exited
            };
            assert_eq!(run.status, status);
            assert_eq!(run.error, (size > limit).then_some("OutputLimit"));
        }
        for seam in 0..4 {
            let original = format!("{}😀🦀", "x".repeat(limit - seam));
            let result = json!({"content": [{"type": "text", "text": original}]});
            let original = result["content"][0]["text"].as_str().unwrap();
            let (text, _) = content(&result);
            assert!(text.len() > limit && text.len() <= limit + 4);
            assert!(text.capacity() <= 2 * (limit + 4));
            assert!(
                original.starts_with(text.as_str()),
                "never synthesize a replacement character"
            );
            let mut saved = Vec::new();
            let run = captured(&mut saved, &text);
            assert_eq!(
                (run.status, run.error),
                (Status::Limit, Some("OutputLimit"))
            );
            assert_eq!(saved.as_slice(), &original.as_bytes()[..limit]);
        }
    }

    #[test]
    fn an_accepted_compact_reply_cannot_expand_past_the_rendering_allowance() {
        use lh_core::conversation::Status;
        // 100 array levels are below JSON's normal recursion limit. This
        // real wire reply is <200 KiB, but its 90,000 deeply indented zeros
        // would need >17 MiB when pretty-printed without a bounded writer.
        let mut wire =
            String::from("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"structuredContent\":");
        wire.push_str(&"[".repeat(100));
        wire.push_str(&"0,".repeat(89_999));
        wire.push('0');
        wire.push_str(&"]".repeat(100));
        wire.push_str("}}\n");
        assert!(wire.len() < 200 * 1024);
        let mut messages = incoming(wire.into_bytes());
        assert_eq!(messages.len(), 1);
        let Value::Object(message) = messages.pop().unwrap().unwrap() else {
            panic!("the accepted reply must be an object")
        };
        let mut result = reply(message).unwrap();
        let (text, error) = content(&result);
        assert!(!error);
        assert!(text.starts_with("[\n  [\n    [\n"));
        assert!(text.len() > 16 * 1024 * 1024);
        assert!(text.len() <= 16 * 1024 * 1024 + 4);
        assert!(text.capacity() <= 2 * (16 * 1024 * 1024 + 4));
        let run = captured(&mut io::sink(), &text);
        assert_eq!(
            (run.status, run.error),
            (Status::Limit, Some("OutputLimit"))
        );
        assert_eq!(run.total, 16 * 1024 * 1024);
        // A schema one line cannot show is written out minified, never
        // prettified: this one would pass 17 MiB if `describe` expanded it.
        let tool = Tool {
            name: "deep".into(),
            description: String::new(),
            input_schema: result["structuredContent"].take(),
            output_schema: None,
            schema_dropped: false,
        };
        let described = describe(&tool);
        assert!(
            described.starts_with("deep\n\ninput: [[["),
            "{described:.64}"
        );
        assert!(described.len() < 1024 * 1024, "{} bytes", described.len());
    }

    #[test]
    fn each_line_is_a_message_or_a_batch_of_them() {
        let lines = b"{\"a\":1}\n \n[{\"b\":2},{\"c\":3}]\n{\"d\":4}";
        let expected = [
            Ok(json!({"a": 1})),
            Ok(json!([{"b": 2}, {"c": 3}])),
            Ok(json!({"d": 4})),
        ];
        assert_eq!(incoming(lines.to_vec()), expected);
        // A line that is no message is skipped, and the next one still read.
        let not = Err("a line that is not a JSON-RPC message".to_owned());
        for line in [
            "not json",
            "\"text\"",
            "[]",
            "[{\"a\":1},2]",
            "[[{\"a\":1}]]",
        ] {
            let lines = format!("{{\"a\":0}}\n{line}\n{{\"b\":1}}\n");
            assert_eq!(
                incoming(lines.into_bytes()),
                [Ok(json!({"a": 0})), not.clone(), Ok(json!({"b": 1}))],
                "{line}"
            );
        }
        // Nine in a row are not a banner: the stream is broken, as no answer
        // can be told from a banner after that.
        let mut flood = incoming("not json\n".repeat(9).into_bytes());
        let broken = flood.pop().unwrap();
        assert_eq!(
            broken,
            Err("it sent a line that is not a JSON-RPC message, 9 in a row".to_owned())
        );
        assert_eq!(flood.len(), NOISE_LIMIT, "{flood:?}");
        // Noise between messages is not noise in a row: a banner before each
        // message leaves every message readable.
        let lines: String = (0..12)
            .map(|n| format!("{{\"n\":{n}}}\nnot json\n"))
            .collect();
        let read = incoming(lines.into_bytes());
        let messages = read.iter().filter(|line| line.is_ok()).count();
        assert_eq!(messages, 12, "{read:?}");
        assert!(
            !(read.iter()).any(|line| matches!(line, Err(why) if why.contains("in a row"))),
            "the streak was never broken: {read:?}"
        );
        // A message of 16 MiB passes; one byte more is kept short.
        let message = |size: usize| {
            let mut line = b"{\"p\":\"".to_vec();
            line.resize(size - 2, b'x');
            line.extend(b"\"}\n");
            line
        };
        assert!(matches!(
            incoming(message(OUTPUT_LIMIT)).as_slice(),
            [Ok(_)]
        ));
        let past = [Err("oversized".to_owned())];
        assert_eq!(incoming(message(OUTPUT_LIMIT + 1)), past);
        // A line that never ends cannot be skipped: the stream is broken.
        let unterminated = vec![b'x'; OUTPUT_LIMIT + 1];
        assert_eq!(
            incoming(unterminated),
            [Err(
                "it sent a message past 16 MiB that never ended".to_owned()
            )]
        );
    }

    #[test]
    fn a_line_past_the_limit_that_does_not_end_in_the_drain_budget_breaks_the_stream() {
        // Exactly what a drain may read: one byte more would end, so a drain
        // without its budget says "never ended" instead of hanging.
        let budget = || (DRAIN_LIMIT * DRAIN_PAGES) as u64;
        // 16 MiB without a newline, then the rest of that budget: skipping it
        // gives up after 64 MiB, rather than reading a runaway stream.
        let line = vec![b'x'; OUTPUT_LIMIT + 1];
        let stream = Cursor::new(line).chain(std::io::repeat(b'y').take(budget()));
        let (sender, receiver) = mpsc::sync_channel(QUEUE);
        let reader = thread::spawn(move || read(stream, &sender));
        let said = (receiver.iter())
            .map(|incoming| match incoming {
                Incoming::Broken(why) => why,
                _ => "not broken".into(),
            })
            .next();
        let expected = format!(
            "it sent a message past {} MiB that did not end in {} MiB",
            OUTPUT_LIMIT / (1024 * 1024),
            DRAIN_LIMIT * DRAIN_PAGES / (1024 * 1024)
        );
        assert_eq!(said, Some(expected));
        joined(reader);
    }

    #[test]
    fn the_reader_holds_a_few_messages_and_stops_when_lh_does() {
        /// One notification per read, without end, counted.
        struct Endless(Arc<AtomicUsize>);
        impl Read for Endless {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                let line = b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n";
                self.0.fetch_add(1, Ordering::SeqCst);
                bytes[..line.len()].copy_from_slice(line);
                Ok(line.len())
            }
        }
        let read_lines = Arc::new(AtomicUsize::new(0));
        let (sender, receiver) = mpsc::sync_channel(QUEUE);
        let source = Endless(Arc::clone(&read_lines));
        let reader = thread::spawn(move || read(source, &sender));
        // It fills the queue, holds one more line, and waits for lh.
        for taken in 0..4 {
            let most = taken + QUEUE + 1;
            assert!(
                until(|| read_lines.load(Ordering::SeqCst) >= most),
                "the reader stopped"
            );
            assert_eq!(read_lines.load(Ordering::SeqCst), most);
            assert!(matches!(receiver.recv(), Ok(Incoming::Messages { .. })));
        }
        drop(receiver);
        joined(reader);
    }

    /// Log-open failures are visible instead of silently draining stderr into nothing.
    #[test]
    fn an_unwritable_stderr_log_refuses_server_start() {
        let fake = fixture("2025-06-18");
        fs::create_dir(fake.dir.path().join("mcp-fake.log")).unwrap();
        let Err(Failure::Failed(why)) = fake.tools() else {
            panic!("log must fail");
        };
        assert!(
            why.contains("could not open its stderr log mcp-fake.log"),
            "{why}"
        );
    }

    /// A stuck or lost helper cannot make cleanup wait without bound or claim capture succeeded.
    #[test]
    fn stderr_completion_is_bounded_and_reports_lost_helpers() {
        let fake = fixture("2025-06-18");
        fake.tools().unwrap();
        let mut server = fake.servers.running.lock().unwrap().remove("fake").unwrap();
        server.stop();
        let clock = Clock::test(None);
        let deadline = clock.now();

        let (sender, receiver) = mpsc::channel();
        server.stderr_done = Some(receiver);
        server.drain_stderr(&clock, deadline);
        assert_eq!(
            server.stderr_error.as_deref(),
            Some("did not drain before the cleanup deadline")
        );
        drop(sender);

        let (sender, receiver) = mpsc::channel();
        drop(sender);
        server.stderr_done = Some(receiver);
        server.drain_stderr(&clock, deadline);
        assert_eq!(
            server.stderr_error.as_deref(),
            Some("its capture helper stopped")
        );

        let (sender, receiver) = mpsc::channel();
        sender
            .send(Err(io::Error::other("cannot save stderr")))
            .unwrap();
        server.stderr_done = Some(receiver);
        server.drain_stderr(&clock, deadline);
        let Failure::Failed(why) = server.died("stopped") else {
            panic!("failure expected");
        };
        assert!(
            why.contains("stderr capture failed: cannot save stderr"),
            "{why}"
        );
    }

    /// A failed log write still drains the pipe but no longer pretends capture succeeded.
    #[test]
    fn stderr_write_failure_is_reported_after_draining() {
        let dir = tempdir();
        let path = dir.path().join("log");
        fs::write(&path, "before").unwrap();
        let mut input = Cursor::new(b"failure reason".to_vec());
        assert!(keep(&mut input, Some(File::open(&path).unwrap())).is_err());
        assert_eq!(input.position(), b"failure reason".len() as u64);
        assert_eq!(fs::read_to_string(path).unwrap(), "before");
    }

    #[test]
    fn a_log_keeps_the_newest_stderr_under_its_limit() {
        let dir = tempdir();
        let path = dir.path().join("mcp-fake.log");
        fs::write(&path, "before\n").unwrap();
        let open = || File::options().read(true).write(true).open(&path).ok();
        let mut stderr = Cursor::new(vec![b'x'; LOG_LIMIT as usize - 7]);
        keep(&mut stderr, open()).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), LOG_LIMIT);
        assert_eq!(stderr.position(), LOG_LIMIT - 7);
        // A full log starts over: what came last is what it keeps.
        let mut stderr = Cursor::new(b"crash reason\n".to_vec());
        keep(&mut stderr, open()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"crash reason\n");
        // Without a log, all is read too.
        let mut stderr = Cursor::new(b"more".to_vec());
        keep(&mut stderr, None).unwrap();
        assert_eq!(stderr.position(), 4);
    }

    #[test]
    fn a_server_gets_only_its_environment_and_restarts_when_it_or_its_directory_changes() {
        let fake = fixture("2025-06-18");
        // The server's whole environment, started with `environment`.
        let started = |environment: &[(&str, &str)]| {
            let mut launch = fake.launch();
            launch.environment = environment
                .iter()
                .map(|(n, v)| (n.into(), v.into()))
                .collect();
            let text = fake.run("fake", &launch, "env");
            serde_json::from_str::<Map<String, Value>>(&text).unwrap()
        };
        let vars = started(&[("LH_TEST_ONE", "1")]);
        assert_eq!(vars["LH_TEST_ONE"], "1");
        assert!(!vars.contains_key("HOME"), "{vars:?}");
        // The same settings keep the server; other ones start it again.
        started(&[("LH_TEST_ONE", "1")]);
        let vars = started(&[("LH_TEST_TWO", "2")]);
        assert!(vars.contains_key("LH_TEST_TWO") && !vars.contains_key("LH_TEST_ONE"));
        assert_eq!(fake.count("initialize"), 2);
        // The same directory keeps the server; another starts it again.
        let (a, b) = (fake.dir.path().join("a"), fake.dir.path().join("b"));
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        for directory in [&a, &a, &b] {
            let launch = Launch {
                directory: Some(directory),
                ..fake.launch()
            };
            fake.run("fake", &launch, "echo");
        }
        assert_eq!(fake.count("initialize"), 4);
    }

    #[test]
    fn a_closed_stdin_fails_before_the_deadline() {
        let fake = fixture("2025-06-18");
        let launch = fake.with(&[("LH_TEST_MCP_CLOSE_STDIN", "1")]);
        let Err(Failure::Failed(why)) = fake.call_in(&launch, "echo") else {
            panic!("a closed stdin must fail before the deadline")
        };
        assert!(why.contains("stopped reading its input"), "{why}");
    }

    #[test]
    fn a_call_that_times_out_stops_the_server_and_a_cancelled_one_tells_it() {
        let fake = fixture("2025-06-18");
        // The server moves the clock an hour and never answers: a timeout
        // stops it, as a notice could only race the kill.
        assert_eq!(fake.call("slow"), Err(Failure::Timeout));
        {
            let running = fake.servers.running.lock().unwrap();
            let server = &running["fake"];
            assert!(!server.alive(), "the timed-out server still runs");
            assert!(server.child().is_none(), "it was not reaped");
            assert!(server.exit().is_some(), "its exit was not recorded");
        }
        // A call cancelled before it goes is not sent.
        // Read whole, as the server may be writing a line.
        let received = fake.dir.path().join("received");
        let calls = || {
            let text = fs::read_to_string(&received).unwrap();
            text.matches(r#""method":"tools/call""#).count()
        };
        assert_eq!(
            fake.call_with("slow", &Flag::new(true)).err(),
            Some(Failure::Cancelled)
        );
        assert_eq!(calls(), 1);
        // One cancelled while it waits, in time for the hour, is.
        let flag = Flag::new(false);
        let bound = (fake.clock.now() + Duration::from_secs(7200), &flag);
        thread::scope(|scope| {
            scope.spawn(|| {
                assert!(until(|| calls() >= 2), "no second call");
                flag.store(true, Ordering::Relaxed);
            });
            let arguments = Map::new();
            let call = (fake.servers).call("fake", &fake.launch(), ("slow", &arguments), bound);
            assert_eq!(call.err(), Some(Failure::Cancelled));
        });
        let cancelled = || {
            (fake.received().into_iter())
                .filter(|m| m["method"] == "notifications/cancelled")
                .map(|m| {
                    (
                        m["params"]["requestId"].clone(),
                        m["params"]["reason"].clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        // The cancelled call was the second request of a second server: the
        // first one was stopped, so only the cancel is announced.
        assert!(until(|| !cancelled().is_empty()), "no notice");
        assert_eq!(cancelled(), [(json!(2), json!("cancelled by the user"))]);
        // The server that was cancelled goes on; the one that timed out is
        // started again.
        assert_eq!(fake.call("echo").unwrap().0, ECHO);
    }

    #[test]
    fn a_server_of_another_version_is_refused_and_one_that_does_not_start_says_why() {
        let fake = fixture("1999-01-01");
        let Err(Failure::Failed(why)) = fake.tools() else {
            panic!("refused")
        };
        let expected = "it speaks MCP \"1999-01-01\"; lh speaks 2025-11-25, 2025-06-18, 2025-03-26, 2024-11-05";
        assert_eq!(why, expected);
        let launch = Launch {
            program: Path::new("/nonexistent/server"),
            ..fake.launch()
        };
        let tools = fake.tools_in(&launch, true, (fake.until(), &Flag::new(false)));
        let Err(Failure::Failed(why)) = tools else {
            panic!("no server")
        };
        assert!(
            why.starts_with("/nonexistent/server did not start: "),
            "{why}"
        );
    }

    #[test]
    fn a_banner_is_skipped_and_a_stream_of_them_ends() {
        let noisy = fixture("2025-06-18");
        let launch = noisy.with(&[("LH_TEST_MCP_NOISE", "2")]);
        let tools = noisy.tools_in(&launch, true, (noisy.until(), &Flag::new(false)));
        assert!(tools.is_ok(), "{:?}", tools.err());
        // The same server serves a call after its banner too.
        assert_eq!(noisy.call_in(&launch, "echo"), Ok(("{}".into(), false)));
        let hopeless = fixture("2025-06-18");
        let launch = hopeless.with(&[("LH_TEST_MCP_NOISE", "9")]);
        let tools = hopeless.tools_in(&launch, true, (hopeless.until(), &Flag::new(false)));
        let Err(Failure::Failed(why)) = tools else {
            panic!("nine noise lines in a row must end the stream")
        };
        assert!(why.contains("not a JSON-RPC message"), "{why}");
        // Without the noise it starts again, fresh, on the next use.
        let clean = hopeless.launch();
        let catalog = hopeless
            .tools_in(&clean, true, (hopeless.until(), &Flag::new(false)))
            .unwrap();
        assert!(
            (catalog.tools.iter()).any(|tool| tool.name == "echo"),
            "a clean start must serve the list the noisy one never answered"
        );
    }

    #[test]
    fn a_notice_during_a_paginated_list_is_not_lost() {
        let fake = fixture("2025-06-18");
        let launch = fake.with(&[
            ("LH_TEST_MCP_LIST", "2,4"),
            ("LH_TEST_MCP_LIST_CHANGED", "1"),
        ]);
        let catalog = fake
            .tools_in(&launch, true, (fake.until(), &Flag::new(false)))
            .unwrap();
        assert_eq!(catalog.tools.len(), 8);
        // The notice came while page one was read, so the catalog is not
        // kept: the next use lists again instead of serving what it missed.
        let read = fake.count("tools/list");
        fake.tools_in(&launch, false, (fake.until(), &Flag::new(false)))
            .unwrap();
        assert!(
            fake.count("tools/list") > read,
            "the stale catalog was kept"
        );
    }

    #[test]
    fn a_changed_tool_list_is_listed_again() {
        let fake = fixture("2025-06-18");
        let launch = fake.with(&[("LH_TEST_MCP_LIST_CHANGED", "1")]);
        let first = fake
            .tools_in(&launch, true, (fake.until(), &Flag::new(false)))
            .unwrap();
        assert!(!first.tools.iter().any(|tool| tool.name == "added"));
        // The notice it sends before the answer makes the catalog stale as
        // it is read, so the next use lists again and the new tool appears.
        let catalog = fake
            .tools_in(&launch, false, (fake.until(), &Flag::new(false)))
            .unwrap();
        assert!(catalog.tools.iter().any(|tool| tool.name == "added"));
        // A tool it stopped naming is gone from the catalog too.
        let catalog = fake
            .tools_in(&launch, false, (fake.until(), &Flag::new(false)))
            .unwrap();
        assert!(!catalog.tools.iter().any(|tool| tool.name == "fail"));
    }

    #[test]
    fn a_timeout_starts_the_server_again_for_the_next_call() {
        let fake = fixture("2025-06-18");
        let flag = Flag::new(false);
        assert_eq!(fake.call_with("slow", &flag).err(), Some(Failure::Timeout));
        assert_eq!(fake.count("initialize"), 1);
        {
            let running = fake.servers.running.lock().unwrap();
            assert!(!running["fake"].alive(), "the timed-out server still runs");
            assert!(running["fake"].child().is_none(), "it was not reaped");
        }
        assert_eq!(fake.call_with("slow", &flag).err(), Some(Failure::Timeout));
        assert_eq!(fake.count("initialize"), 2, "a timeout starts it again");
    }

    #[test]
    fn a_call_that_times_out_kills_a_server_that_ignores_term_and_its_stdin_closing() {
        let fake = fixture("2025-06-18");
        assert_eq!(fake.call("echo").unwrap().0, ECHO);
        // It ignores TERM and parks with its stdin closed: only a kill ends
        // it, so the timeout itself, not the next use, must leave nothing
        // running.
        assert_eq!(fake.call("deaf"), Err(Failure::Timeout));
        let mut running = fake.servers.running.lock().unwrap();
        let server = running.remove("fake").unwrap();
        drop(running);
        assert!(server.child().is_none(), "the timed-out server still runs");
        assert!(
            server.exit().is_some_and(|exit| exit.code().is_none()),
            "it was not killed: {:?}",
            server.exit()
        );
    }

    #[test]
    fn an_initialize_answer_past_the_limit_fails_the_start() {
        let fake = fixture("2025-06-18");
        // Past 16 MiB of padding in the initialize answer: the server is no use
        // started, so it is stopped, and named as a failed start rather than
        // as a kept output of one that still runs.
        let launch = fake.with(&[("LH_TEST_MCP_INIT_PAD", "17000000")]);
        let tools = fake.tools_in(&launch, true, (fake.until(), &Flag::new(false)));
        let expected = Failure::Failed(format!(
            "its answer to initialize was past the {} MiB lh keeps",
            OUTPUT_LIMIT / (1024 * 1024)
        ));
        assert_eq!(tools.err(), Some(expected));
        // A start that fails inserts nothing; the partial server it dropped
        // was stopped and reaped by its own `Drop`, as `failed_helper_start_`
        // `reaps_the_guarded_server` checks for the same path.
        assert!(fake.servers.running.lock().unwrap().is_empty());
    }

    #[test]
    fn an_answer_past_the_limit_is_kept_short_and_the_server_survives() {
        let fake = fixture("2025-06-18");
        let launch = fake.with(&[("LH_TEST_MCP_OVERSIZED", "1")]);
        let flag = Flag::new(false);
        let empty = Map::new();
        let call = |tool: &str| {
            fake.servers
                .call("fake", &launch, (tool, &empty), (fake.until(), &flag))
        };
        let Err(Failure::Oversized(bytes)) = call("huge") else {
            panic!("17 MiB is past the limit")
        };
        assert_eq!(bytes.len(), lh_core::conversation::OUTPUT_LIMIT);
        assert_eq!(call("echo").unwrap()["content"][0]["text"], "{}");
        assert_eq!(fake.count("initialize"), 1, "it answered, and stayed");
    }

    #[test]
    fn an_oversized_answer_to_another_request_is_not_this_ones() {
        let fake = fixture("2025-06-18");
        let launch = fake.with(&[("LH_TEST_MCP_OVERSIZED", "1")]);
        // The server answers an older id with 17 MiB first: lh skips that
        // answer and reads the one it waits for.
        assert_eq!(fake.call_in(&launch, "stale"), Ok(("fresh".into(), false)));
    }

    #[test]
    fn a_stale_oversized_answer_does_not_hold_a_call_past_its_deadline() {
        let fake = fixture("2025-06-18");
        let launch = fake.with(&[("LH_TEST_MCP_STALE_MS", "3600000")]);
        // The only answer names an older request, and the clock has moved an
        // hour: the call times out rather than take it.
        assert_eq!(fake.call_in(&launch, "stale"), Err(Failure::Timeout));
    }

    #[test]
    fn a_schema_past_the_limit_is_dropped_and_described_as_such() {
        let fake = fixture("2025-06-18");
        let launch = fake.with(&[("LH_TEST_MCP_BIG_SCHEMA", "1")]);
        let catalog = fake
            .tools_in(&launch, true, (fake.until(), &Flag::new(false)))
            .unwrap();
        let big = (catalog.tools.iter())
            .find(|tool| tool.name == "big")
            .expect("a tool is listed whatever its schema");
        assert!(big.schema_dropped);
        assert_eq!(big.input_schema, json!({}));
        assert!(
            big.output_schema.is_none(),
            "300 KiB is past the schema limit"
        );
        let described = describe(big);
        assert!(described.contains("too large to show"), "{described}");
        assert!(!described.contains("output:"), "{described}");
        assert!(
            listing(catalog.tools.iter(), 0).contains("big: "),
            "still listed"
        );
    }

    #[test]
    fn a_catalog_keeps_its_byte_limit_and_says_how_many_it_dropped() {
        let (mut catalog, mut kept, mut dropped) = (Vec::new(), 0, 0);
        let held = |tool: &Tool| {
            let schema = tool.output_schema.as_ref().map_or(0, size);
            tool.description.len() + size(&tool.input_schema) + schema
        };
        for n in 0..600 {
            retain(
                &mut catalog,
                (&mut kept, &mut dropped),
                Tool {
                    name: format!("t{n}"),
                    description: "d".repeat(DESCRIPTION_LIMIT),
                    input_schema: json!({"type": "object"}),
                    output_schema: None,
                    schema_dropped: false,
                },
            );
        }
        // The catalog's own bytes, summed, say what it holds: not the
        // counter `retain` keeps.
        let bytes: usize = catalog.iter().map(held).sum();
        assert!(bytes <= CATALOG_LIMIT, "{bytes} > {CATALOG_LIMIT}");
        assert!(
            bytes + held(&catalog[0]) > CATALOG_LIMIT,
            "it stopped at {bytes}"
        );
        assert_eq!(catalog.len() + dropped, 600);
        let said = format!("… {dropped} more tools were too large to keep\n");
        let words = listing(catalog.iter(), dropped);
        assert!(words.contains(&said), "{words}");
        // One tool left out is one tool.
        assert!(listing(std::iter::empty(), 1).contains("… 1 more tool was too large to keep"));
    }

    #[test]
    fn a_catalog_past_its_limit_keeps_names_and_says_how_many_it_left_out() {
        let fake = fixture("2025-06-18");
        // 600 tools of 16 KiB each: 9.4 MiB of one line, under the 16 MiB
        // limit, and twice what the catalog keeps.
        let launch = fake.with(&[("LH_TEST_MCP_LIST", "1,600"), ("LH_TEST_MCP_FAT", "1")]);
        let catalog = fake
            .tools_in(&launch, true, (fake.until(), &Flag::new(false)))
            .unwrap();
        // 9.4 MiB of descriptions do not fit in four.
        assert!(catalog.dropped > 0, "{catalog:?}");
        assert_eq!(catalog.tools.len() + catalog.dropped, 600);
        let held: usize = (catalog.tools.iter())
            .map(|tool| tool.description.len() + size(&tool.input_schema))
            .sum();
        assert!(held <= CATALOG_LIMIT, "{held} > {CATALOG_LIMIT}");
        // Each description was cut where lh keeps it, and says so.
        let kept = &catalog.tools[0];
        assert_eq!(kept.description.len(), DESCRIPTION_LIMIT + "…".len());
        assert!(kept.description.ends_with('…'), "{}", kept.description);
        // The names it kept are listed, and the rest are counted.
        let words = listing(catalog.tools.iter(), catalog.dropped);
        assert!(words.starts_with("t0_0: d\n"), "{}", &words[..64]);
        let said = format!("… {} more tools were too large to keep", catalog.dropped);
        assert!(words.contains(&said), "{said}");
    }

    #[test]
    fn a_description_is_cut_at_a_character_boundary_and_a_schema_is_counted() {
        assert_eq!(cut("abc".into(), 8), "abc");
        // Five bytes end inside the third `é`: the cut backs up to four.
        let cut_text = cut("ééé".into(), 5);
        assert_eq!(cut_text, "éé…");
        assert_eq!(size(&json!({"a": 1})), 7);
        assert_eq!(size(&json!({})), 2);
    }

    #[test]
    fn a_signature_says_what_a_schema_says_in_one_line() {
        let one = |properties: Value, required: Value| {
            signature(&json!({"type": "object", "properties": properties, "required": required}))
        };
        assert_eq!(
            one(json!({"query": {"type": "string"}}), json!(["query"])).unwrap(),
            "{query: string}"
        );
        assert_eq!(
            one(json!({"limit": {"type": "number"}}), json!([])).unwrap(),
            "{limit?: number}"
        );
        assert_eq!(
            one(json!({"kind": {"enum": ["a", "b"]}}), json!([])).unwrap(),
            r#"{kind?: "a" | "b"}"#
        );
        assert_eq!(
            one(
                json!({"tags": {"type": "array", "items": {"type": "string"}}}),
                json!([])
            )
            .unwrap(),
            "{tags?: string[]}"
        );
        assert_eq!(
            one(json!({"filter": {"type": "object"}}), json!([])).unwrap(),
            "{filter?: { … }}"
        );
        // A format narrows a scalar: what `date-time` allows, plain `string`
        // does not say.
        assert_eq!(
            one(
                json!({"after": {"type": "string", "format": "date-time"}}),
                json!([])
            )
            .unwrap(),
            "{after?: string(date-time)}"
        );
        assert_eq!(signature(&json!({"type": "object"})).unwrap(), "{}");
        assert_eq!(
            signature(&json!({"type": "object", "additionalProperties": false})).unwrap(),
            "{} closed"
        );
        // A six-property schema reads in at most a third of the pretty JSON
        // `describe` printed before this: one line, not one field per line.
        let six = json!({"type": "object", "properties": {
            "query": {"type": "string", "description": "What to look for."},
            "limit": {"type": "number", "description": "How many to give."},
            "kind": {"enum": ["a", "b"], "description": "Which kind."},
            "tags": {"type": "array", "items": {"type": "string"},
                "description": "Tags to narrow by."},
            "filter": {"type": "object", "description": "A filter to apply."},
            "after": {"type": "string", "format": "date-time",
                "description": "Only those after this."},
        }, "required": ["query"]});
        let pretty = serde_json::to_string_pretty(&six).unwrap().len();
        let line = signature(&six).unwrap();
        assert!(line.len() * 3 <= pretty, "{} vs {pretty}", line.len());
        assert!(line.contains("after?: string(date-time)"), "{line}");
        // What one line cannot show falls back to JSON, never to a guess.
        assert_eq!(signature(&json!({"$ref": "#/$defs/x"})), None);
        // Arguments are one object: a schema that says otherwise is no
        // signature, and must not read as "no arguments".
        assert_eq!(signature(&json!({"type": "array"})), None);
        assert_eq!(signature(&json!({"type": "string"})), None);
        assert_eq!(signature(&json!({"type": ["null", "string"]})), None);
        let nullable = json!({"type": ["object", "null"], "properties": {"a": {"type": "string"}}});
        assert_eq!(signature(&nullable), Some("{a?: string}".into()));
        // An object beside another type cannot be drawn as one: the other
        // type would vanish from the line.
        assert_eq!(
            signature(
                &json!({"type": ["string", "object"], "properties": {"a": {"type": "string"}}})
            ),
            None
        );
        assert_eq!(
            signature(&json!({"type": "object", "properties": {"a": {}}})),
            None
        );
        let dropped = Tool {
            name: "big".into(),
            description: String::new(),
            input_schema: json!({}),
            output_schema: None,
            schema_dropped: true,
        };
        assert!(describe(&dropped).contains("too large to show"));
    }
}
