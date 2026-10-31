//! MCP servers over stdio: one JSON-RPC message per line, each server in its
//! own process group, started on first use and stopped with lh. lh only uses
//! tools: it lists them and calls one. It answers a server's `ping` and
//! refuses any other request, and answers a batch's requests in one batch.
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
    collections::BTreeMap,
    ffi::OsString,
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom, Write},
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
    /// Where it runs: the submitting `lh` process's directory, else lh's.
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
#[derive(Clone, Debug)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub output_schema: Option<Value>,
}

/// Why a request got no answer.
#[derive(Debug, PartialEq)]
pub enum Failure {
    Timeout,
    Cancelled,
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
    ) -> Result<Vec<Tool>, Failure> {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        let server = self.ready(&mut running, name, launch, until)?;
        if fresh || server.tools.is_none() {
            server.tools = Some(server.list(until)?);
        }
        Ok(server.tools.clone().unwrap_or_default())
    }
    /// Calls `tool` of server `name` with `arguments`: its result.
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
            if server.dead || server.launch != launch.settings() {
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
    },
    /// The server broke the protocol; in words. Nothing follows.
    Broken(String),
}
/// One running server.
struct Server {
    name: String,
    launch: Settings,
    /// Until it is stopped: once reaped, its group is never signalled again.
    child: Option<Child>,
    /// How it exited, once stopped.
    exit: Option<ExitStatus>,
    /// To the writer thread; dropped, it closes the server's stdin.
    writer: Option<SyncSender<Vec<u8>>>,
    incoming: Receiver<Incoming>,
    next: u64,
    tools: Option<Vec<Tool>>,
    /// It exited or broke the protocol: the next use starts it again.
    dead: bool,
    /// Its stderr goes to its log in the session directory.
    logged: bool,
    clock: Clock,
}
impl Server {
    /// Starts and initializes server `name`.
    fn start(
        name: &str,
        launch: &Launch,
        until: (Instant, &Flag),
        clock: &Clock,
    ) -> Result<Self, Failure> {
        if let Some(stop) = stopped(clock, until) {
            return Err(stop);
        }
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
        let mut child = command.spawn().map_err(|error| {
            Failure::Failed(format!(
                "{} did not start: {error}",
                launch.program.display()
            ))
        })?;
        let (stdin, stdout, stderr) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (stdin, stdout) = (stdin.unwrap(), stdout.unwrap());
        if let (Some(logs), Some(stderr)) = (launch.logs, stderr) {
            let log = (logs.file(&log(name), Open::Either)).ok();
            thread::spawn(move || keep(stderr, log));
        }
        let (sender, incoming) = mpsc::sync_channel(QUEUE);
        thread::spawn(move || read(stdout, &sender));
        let (writer, lines) = mpsc::sync_channel(QUEUE);
        thread::spawn(move || write(stdin, &lines));
        let mut server = Self {
            name: name.into(),
            launch: launch.settings(),
            child: Some(child),
            exit: None,
            writer: Some(writer),
            incoming,
            next: 0,
            tools: None,
            dead: false,
            logged: launch.logs.is_some(),
            clock: clock.clone(),
        };
        let params = json!({
            "protocolVersion": VERSIONS[0],
            "capabilities": {},
            "clientInfo": {"name": NAME, "version": env!("CARGO_PKG_VERSION")},
        });
        let reply = server.request("initialize", params, until)?;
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
    /// Every page of the tool list, without tools whose names lh cannot
    /// pass on.
    fn list(&mut self, until: (Instant, &Flag)) -> Result<Vec<Tool>, Failure> {
        let (mut tools, mut cursor) = (Vec::new(), None);
        for _ in 0..PAGE_LIMIT {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let reply = self.request("tools/list", params, until)?;
            let Some(page) = reply.get("tools").and_then(Value::as_array) else {
                return Err(Failure::Failed("its tool list has no tools array".into()));
            };
            for tool in page {
                let name = tool.get("name").and_then(Value::as_str);
                let Some(name) = name.filter(|name| tool_named(name)) else {
                    continue;
                };
                let description = tool.get("description").and_then(Value::as_str);
                tools.push(Tool {
                    name: name.into(),
                    description: description.unwrap_or("").into(),
                    input_schema: tool.get("inputSchema").cloned().unwrap_or(json!({})),
                    output_schema: tool.get("outputSchema").cloned(),
                });
            }
            if tools.len() > TOOL_LIMIT {
                return Err(Failure::Failed(format!(
                    "it lists more than {TOOL_LIMIT} tools"
                )));
            }
            cursor = reply
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if cursor.is_none() {
                return Ok(tools);
            }
        }
        Err(Failure::Failed(format!(
            "its tool list passed {PAGE_LIMIT} pages"
        )))
    }
    /// Sends request `method` and waits for its answer, until the deadline
    /// or the flag; then tells the server lh stopped waiting. One already
    /// past them is not sent.
    fn request(
        &mut self,
        method: &str,
        params: Value,
        until: (Instant, &Flag),
    ) -> Result<Value, Failure> {
        if let Some(stop) = stopped(&self.clock, until) {
            return Err(stop);
        }
        self.next += 1;
        let id = Value::from(self.next);
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let mut unsent = Some(line(&request));
        loop {
            // The queue may still hold answers to a server that only now
            // reads again: the request waits for room, not dropped.
            if let Some(line) = unsent.take() {
                unsent = self.queue(line);
            }
            match self.incoming.recv_timeout(Duration::from_millis(5)) {
                Ok(Incoming::Messages { messages, batch }) => {
                    if let Some(message) = self.answer(messages, batch, Some(&id)) {
                        return reply(message);
                    }
                }
                Ok(Incoming::Broken(why)) => return Err(self.died(&why)),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(self.died("it exited before it answered"));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            let Some(stop) = stopped(&self.clock, until) else {
                continue;
            };
            if method == "initialize" {
                // A server half started is not used again.
                self.dead = true;
            } else {
                let reason = if stop == Failure::Cancelled {
                    "cancelled by the user"
                } else {
                    "timed out"
                };
                let params = json!({"requestId": id, "reason": reason});
                self.send(json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": params}));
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
        for message in messages {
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
                Ok(Incoming::Messages { messages, batch }) => {
                    self.answer(messages, batch, None);
                }
                Ok(Incoming::Broken(_)) | Err(TryRecvError::Disconnected) => {
                    self.dead = true;
                    return;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        let pid = (self.child.as_ref()).map(|child| child.id() as libc::pid_t);
        self.dead |= pid.is_some_and(|pid| executor::exited(pid).unwrap_or(false));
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
        self.queue(line(&message));
    }
    /// Queues `line` for the writer thread; gives it back if the queue is
    /// full. A server whose stdin closed shows as one that exited.
    fn queue(&self, line: Vec<u8>) -> Option<Vec<u8>> {
        match self.writer.as_ref()?.try_send(line) {
            Err(TrySendError::Full(line)) => Some(line),
            _ => None,
        }
    }
    /// Stops a server that broke or exited; why, with how it exited and
    /// where its stderr is.
    fn died(&mut self, why: &str) -> Failure {
        self.dead = true;
        let exit = self.stop().map_or(String::new(), |exit| match exit.code() {
            Some(code) => format!(" (exit {code})"),
            None => " (killed)".into(),
        });
        Failure::Failed(match self.logged {
            true => format!(
                "{why}{exit}; its stderr is in {} in the session directory",
                log(&self.name)
            ),
            false => format!("{why}{exit}"),
        })
    }
    /// Stops it alone; how it exited.
    fn stop(&mut self) -> Option<ExitStatus> {
        let clock = self.clock.clone();
        stop([&mut *self], &clock);
        self.exit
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
/// group, then reaps each leader. A leader is not reaped before, so its
/// group's ID stays the server's; after, stopping again only says how it
/// exited. The grace sleeps on the clock, so a test clock passes it at once.
fn stop<'a>(servers: impl IntoIterator<Item = &'a mut Server>, clock: &Clock) {
    let mut running: Vec<_> = (servers.into_iter())
        .filter(|server| server.child.is_some())
        .collect();
    let pid = |server: &Server| server.child.as_ref().expect("unreaped").id() as libc::pid_t;
    for server in &mut running {
        server.writer.take();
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
        // SAFETY: as above; the leader is still unreaped.
        unsafe {
            libc::kill(-pid(server), libc::SIGKILL);
        }
        let mut child = server.child.take().expect("unreaped");
        server.exit = child.wait().ok();
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `message` as one line.
fn line(message: &Value) -> Vec<u8> {
    let mut line = message.to_string().into_bytes();
    line.push(b'\n');
    line
}
/// The result of a reply, or its error in words.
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
/// Passes on the messages of each line of `stdout`, one or a batch, until
/// it ends, breaks the protocol, or lh stops taking them.
fn read(stdout: impl Read, sender: &SyncSender<Incoming>) {
    let mut reader = BufReader::new(stdout);
    loop {
        let Ok(line) = file::line(&mut reader, OUTPUT_LIMIT + 1) else {
            return;
        };
        if line.is_empty() {
            return;
        }
        let message = line.strip_suffix(b"\n").unwrap_or(&line);
        let messages = if message.len() > OUTPUT_LIMIT {
            let most = OUTPUT_LIMIT / (1024 * 1024);
            Err(format!("it sent a message past {most} MiB"))
        } else if message.trim_ascii().is_empty() {
            continue;
        } else {
            let object = |value| match value {
                Value::Object(message) => Some(message),
                _ => None,
            };
            let messages = match serde_json::from_slice(message) {
                Ok(Value::Array(batch)) if !batch.is_empty() => (batch.into_iter())
                    .map(object)
                    .collect::<Option<_>>()
                    .map(|messages| (messages, true)),
                Ok(value) => object(value).map(|message| (vec![message], false)),
                Err(_) => None,
            };
            messages.ok_or_else(|| "it sent a line that is not a JSON-RPC message".into())
        };
        let incoming = match messages {
            Ok((messages, batch)) => Incoming::Messages { messages, batch },
            Err(why) => {
                let _ = sender.send(Incoming::Broken(why));
                return;
            }
        };
        if sender.send(incoming).is_err() {
            return;
        }
    }
}
/// Writes each line to the server's stdin, until it stops reading or lh
/// closes it.
fn write(mut stdin: ChildStdin, lines: &Receiver<Vec<u8>>) {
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
fn keep(mut stderr: impl Read, log: Option<File>) {
    let mut log = log.and_then(|mut log| {
        let size = log.seek(SeekFrom::End(0)).ok()?;
        Some((log, size))
    });
    let mut bytes = [0u8; 8192];
    while let Ok(count @ 1..) = stderr.read(&mut bytes) {
        let Some((file, size)) = &mut log else {
            continue;
        };
        if *size + count as u64 > LOG_LIMIT {
            *size = 0;
            if file.set_len(0).and_then(|()| file.rewind()).is_err() {
                log = None;
                continue;
            }
        }
        if file.write_all(&bytes[..count]).is_err() {
            log = None;
            continue;
        }
        *size += count as u64;
    }
}

/// The text a `tools/call` result reads as, and whether it is an error: its
/// text parts, else its structured content as JSON, then one line naming
/// each other part.
pub fn content(result: &Value) -> (String, bool) {
    let error = result.get("isError") == Some(&Value::Bool(true));
    let parts = result.get("content").and_then(Value::as_array);
    let (mut lines, mut others) = (Vec::new(), Vec::new());
    for part in parts.into_iter().flatten() {
        match (part.get("type").and_then(Value::as_str), part.get("text")) {
            (Some("text"), Some(Value::String(text))) => lines.push(text.clone()),
            _ => others.push(named(part)),
        }
    }
    if let Some(structured) = result.get("structuredContent").filter(|_| lines.is_empty()) {
        lines.push(serde_json::to_string_pretty(structured).unwrap_or_default());
    }
    lines.extend(others);
    (lines.join("\n"), error)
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
/// first line.
pub fn listing(tools: &[Tool]) -> String {
    let line = |tool: &Tool| match tool.description.lines().next().map(str::trim) {
        Some(first) if !first.is_empty() => {
            format!("{}: {}\n", tool.name, text::prefix(first, 512))
        }
        _ => format!("{}\n", tool.name),
    };
    match tools {
        [] => "the server lists no tools\n".into(),
        tools => tools.iter().map(line).collect(),
    }
}
/// One tool as the model reads it: its whole description, then its schemas.
pub fn describe(tool: &Tool) -> String {
    let pretty = |schema: &Value| serde_json::to_string_pretty(schema).unwrap_or_default();
    let mut text = format!("{}\n", tool.name);
    if !tool.description.is_empty() {
        text = text + tool.description.trim_end() + "\n";
    }
    text = text + "\ninputSchema: " + &pretty(&tool.input_schema) + "\n";
    if let Some(schema) = &tool.output_schema {
        text = text + "\noutputSchema: " + &pretty(schema) + "\n";
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_restarts_for_its_directory_not_the_terminals_own_variables() {
        let launch = |pwd: &str, directory: &'static str| {
            let environment = [("PWD", pwd), ("TERM_SESSION_ID", pwd), ("PATH", "/bin")];
            let environment = environment.map(|(name, value)| (name.into(), value.into()));
            Launch {
                program: Path::new("/bin/server"),
                args: &[],
                environment: environment.into(),
                directory: Some(Path::new(directory)),
                logs: None,
            }
            .settings()
        };
        assert_eq!(launch("/a", "/a"), launch("/a/.", "/a"));
        assert_ne!(launch("/a", "/a"), launch("/a", "/b"));
    }
    use lh_testkit::{TempDir, joined, mcp_command, mcp_server, tempdir, until};
    use std::{
        fs,
        io::Cursor,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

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
        Fixture {
            logs: Directory::open(dir.path()).unwrap(),
            dir,
            command,
            servers: Servers::new(clock.clone()),
            clock,
        }
    }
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
        fn until(&self) -> Instant {
            self.clock.now() + Duration::from_secs(60)
        }
        fn tools(&self) -> Result<Vec<Tool>, Failure> {
            let flag = Flag::new(false);
            (self.servers).tools("fake", &self.launch(), true, (self.until(), &flag))
        }
        /// How many tools the server lists as `PAGES,TOOLS` of them.
        fn listed(&self, list: &str) -> Result<usize, Failure> {
            let mut launch = self.launch();
            launch
                .environment
                .push(("LH_TEST_MCP_LIST".into(), list.into()));
            let flag = Flag::new(false);
            let tools = (self.servers).tools("fake", &launch, true, (self.until(), &flag));
            tools.map(|tools| tools.len())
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
        /// Each message the server read, in order.
        fn received(&self) -> Vec<Value> {
            let text = fs::read_to_string(self.dir.path().join("received")).unwrap();
            text.lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
        fn methods(&self) -> Vec<String> {
            let received = self.received().into_iter();
            received
                .map(|m| m["method"].as_str().unwrap_or("").into())
                .collect()
        }
    }

    #[test]
    fn a_server_lists_describes_and_calls_its_tools() {
        let fake = fixture("2025-06-18");
        let tools = fake.tools().unwrap();
        let names: Vec<_> = tools.iter().map(|tool| tool.name.as_str()).collect();
        // Both pages, without the name lh cannot pass on.
        assert_eq!(
            names,
            [
                "echo",
                "fail",
                "structured",
                "parts",
                "crash",
                "slow",
                "ping",
                "env"
            ]
        );
        let listed = listing(&tools);
        assert!(listed.starts_with("echo: Gives its arguments back.\nfail: Fails.\nstructured\n"));
        assert_eq!(listing(&[]), "the server lists no tools\n");
        let described = describe(&tools[2]);
        assert!(described.starts_with("structured\n\ninputSchema: {"));
        assert!(described.contains("\noutputSchema: {"));
        assert!(!describe(&tools[0]).contains("outputSchema"));
        // Calls: text, an error, structured content, and other parts named.
        assert_eq!(fake.call("echo").unwrap(), (r#"{"a":[1]}"#.into(), false));
        assert_eq!(fake.call("fail").unwrap(), ("it failed".into(), true));
        assert_eq!(fake.call("structured").unwrap().0, "{\n  \"n\": 1\n}");
        assert_eq!(
            fake.call("parts").unwrap().0,
            "see\n[image, not shown: image/png, 3 bytes]\n[resource_link, not shown: file:///x]"
        );
        let received = fake.received();
        let initialize = &received[0]["params"];
        assert_eq!(initialize["protocolVersion"], VERSIONS[0]);
        assert_eq!(initialize["clientInfo"]["name"], NAME);
        assert_eq!(received[1]["method"], "notifications/initialized");
        assert_eq!(received[3]["params"]["cursor"], "2");
        // One server served them all.
        let methods = fake.methods();
        assert_eq!(methods.iter().filter(|m| *m == "initialize").count(), 1);
    }

    #[test]
    fn lh_answers_ping_and_refuses_other_requests() {
        let fake = fixture("2024-11-05");
        let (text, error) = fake.call("ping").unwrap();
        assert!(!error);
        let answers: Vec<Value> = (text.lines())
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
    fn a_server_that_exits_starts_again_on_next_use() {
        let fake = fixture("2025-03-26");
        let Err(Failure::Failed(why)) = fake.call("crash") else {
            panic!("the crash is a failure")
        };
        assert_eq!(
            why,
            "it exited before it answered (exit 3); its stderr is in mcp-fake.log in the session directory"
        );
        // Its stderr reaches the log once the pipe drains.
        let log = fake.dir.path().join("mcp-fake.log");
        let logged = || {
            fs::read_to_string(&log)
                .unwrap_or_default()
                .contains("crashing on purpose")
        };
        assert!(until(logged), "no stderr in the log");
        assert_eq!(fake.call("echo").unwrap().0, r#"{"a":[1]}"#);
        let methods = fake.methods();
        assert_eq!(methods.iter().filter(|m| *m == "initialize").count(), 2);
    }

    #[test]
    fn a_server_that_died_is_reaped_once_and_never_signalled_again() {
        let fake = fixture("2025-06-18");
        assert!(fake.call("crash").is_err());
        let mut running = fake.servers.running.lock().unwrap();
        let mut server = running.remove("fake").unwrap();
        // Reaped, it has no process left to signal, so dropping it, as
        // starting it again would, only says how it exited.
        assert!(server.child.is_none());
        assert_eq!(server.stop().and_then(|exit| exit.code()), Some(3));
        assert_eq!(server.stop().and_then(|exit| exit.code()), Some(3));
    }

    #[test]
    fn a_server_that_floods_lh_waits_for_it_and_lh_goes_on() {
        let fake = fixture("2025-06-18");
        assert_eq!(fake.call("flood").unwrap().0, "flooded");
        assert_eq!(fake.call("echo").unwrap().0, r#"{"a":[1]}"#);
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
        let pid = running["fake"].child.as_ref().unwrap().id() as libc::pid_t;
        drop(running);
        assert!(until(|| executor::exited(pid).unwrap()), "it did not exit");
        assert_eq!(fake.call("echo").unwrap().0, r#"{"a":[1]}"#);
        let methods = fake.methods();
        assert_eq!(methods.iter().filter(|m| *m == "initialize").count(), 2);
    }

    #[test]
    fn lh_answers_a_batchs_requests_in_one_batch() {
        let fake = fixture("2025-06-18");
        // A batch of notifications gets no answer, so the first line the
        // server reads answers its batch of requests.
        let answers: Value = serde_json::from_str(&fake.call("batch").unwrap().0).unwrap();
        let unknown = json!({"code": -32601, "message": "Method not found"});
        assert_eq!(
            answers,
            json!([
                {"jsonrpc": "2.0", "id": "b1", "result": {}},
                {"jsonrpc": "2.0", "id": "b2", "error": unknown}
            ])
        );
        // The batch that held the reply had a ping too: lh answered it.
        assert_eq!(fake.call("echo").unwrap().0, r#"{"a":[1]}"#);
        let pong = json!([{"jsonrpc": "2.0", "id": "b3", "result": {}}]);
        assert!(fake.received().contains(&pong));
    }

    #[test]
    fn servers_that_ignore_term_stop_together_in_one_grace_period() {
        let fake = fixture("2025-06-18");
        let flag = Flag::new(false);
        let (arguments, until) = (Map::new(), (fake.until(), &flag));
        let names = ["a", "b", "c", "d"];
        for name in names {
            let call = (fake.servers).call(name, &fake.launch(), ("stubborn", &arguments), until);
            assert_eq!(content(&call.unwrap()).0, "stubborn");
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
        let flag = Flag::new(false);
        let arguments = Map::new();
        for servers in &sets {
            for name in ["a", "b"] {
                let result = servers.call(
                    name,
                    &fake.launch(),
                    ("stubborn", &arguments),
                    (fake.until(), &flag),
                );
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
        assert_eq!(fake.listed("64,16"), Ok(TOOL_LIMIT));
        assert_eq!(
            fake.listed("1,1025"),
            Err(Failure::Failed("it lists more than 1024 tools".into()))
        );
        assert_eq!(
            fake.listed("65,1"),
            Err(Failure::Failed("its tool list passed 64 pages".into()))
        );
    }

    /// What the reader passes on from `bytes`: each message or batch, or
    /// why it broke.
    fn incoming(bytes: Vec<u8>) -> Vec<Result<Value, String>> {
        let (sender, receiver) = mpsc::sync_channel(QUEUE);
        thread::spawn(move || read(Cursor::new(bytes), &sender));
        (receiver.iter())
            .map(|incoming| match incoming {
                Incoming::Messages { messages, batch } => {
                    let mut messages = messages.into_iter().map(Value::Object);
                    match batch {
                        true => Ok(Value::Array(messages.collect())),
                        false => Ok(messages.next().unwrap()),
                    }
                }
                Incoming::Broken(why) => Err(why),
            })
            .collect()
    }

    #[test]
    fn each_line_is_a_message_or_a_batch_of_them() {
        let lines = b"{\"a\":1}\n \n[{\"b\":2},{\"c\":3}]\n{\"d\":4}";
        assert_eq!(
            incoming(lines.to_vec()),
            [
                Ok(json!({"a": 1})),
                Ok(json!([{"b": 2}, {"c": 3}])),
                Ok(json!({"d": 4}))
            ]
        );
        // Anything else breaks the protocol, and nothing follows.
        let not = Err("it sent a line that is not a JSON-RPC message".to_owned());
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
                [Ok(json!({"a": 0})), not.clone()],
                "{line}"
            );
        }
        // A message of 16 MiB passes; one byte more breaks.
        let message = |size: usize| {
            let mut line = b"{\"p\":\"".to_vec();
            line.resize(size - 2, b'x');
            line.extend(b"\"}\n");
            line
        };
        let passed = incoming(message(OUTPUT_LIMIT));
        assert!(matches!(passed.as_slice(), [Ok(_)]));
        assert_eq!(
            incoming(message(OUTPUT_LIMIT + 1)),
            [Err("it sent a message past 16 MiB".to_owned())]
        );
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
            let held = || read_lines.load(Ordering::SeqCst) >= most;
            assert!(until(held), "the reader stopped");
            assert_eq!(read_lines.load(Ordering::SeqCst), most);
            assert!(matches!(receiver.recv(), Ok(Incoming::Messages { .. })));
        }
        drop(receiver);
        joined(reader);
    }

    #[test]
    fn a_log_keeps_the_newest_stderr_under_its_limit() {
        let dir = tempdir();
        let path = dir.path().join("mcp-fake.log");
        fs::write(&path, "before\n").unwrap();
        let open = || File::options().read(true).write(true).open(&path).ok();
        let mut stderr = Cursor::new(vec![b'x'; LOG_LIMIT as usize - 7]);
        keep(&mut stderr, open());
        assert_eq!(fs::metadata(&path).unwrap().len(), LOG_LIMIT);
        assert_eq!(stderr.position(), LOG_LIMIT - 7);
        // A full log starts over: what came last is what it keeps.
        let mut stderr = Cursor::new(b"crash reason\n".to_vec());
        keep(&mut stderr, open());
        assert_eq!(fs::read(&path).unwrap(), b"crash reason\n");
        // Without a log, all is read too.
        let mut stderr = Cursor::new(b"more".to_vec());
        keep(&mut stderr, None);
        assert_eq!(stderr.position(), 4);
    }

    #[test]
    fn a_server_gets_only_its_environment_and_restarts_when_it_changes() {
        let fake = fixture("2025-06-18");
        let flag = Flag::new(false);
        // The server's whole environment, started with `environment`.
        let started = |environment: &[(&str, &str)]| {
            let mut launch = fake.launch();
            launch.environment = (environment.iter())
                .map(|(name, value)| (name.into(), value.into()))
                .collect();
            let (arguments, until) = (Map::new(), (fake.until(), &flag));
            let result = (fake.servers).call("fake", &launch, ("env", &arguments), until);
            serde_json::from_str::<Map<String, Value>>(&content(&result.unwrap()).0).unwrap()
        };
        let vars = started(&[("LH_TEST_ONE", "1")]);
        assert_eq!(vars["LH_TEST_ONE"], "1");
        assert!(!vars.contains_key("HOME"), "{vars:?}");
        // The same settings keep the server; other ones start it again.
        started(&[("LH_TEST_ONE", "1")]);
        let vars = started(&[("LH_TEST_TWO", "2")]);
        assert!(vars.contains_key("LH_TEST_TWO") && !vars.contains_key("LH_TEST_ONE"));
        let methods = fake.methods();
        assert_eq!(methods.iter().filter(|m| *m == "initialize").count(), 2);
    }

    #[test]
    fn a_server_started_in_one_directory_serves_no_other() {
        let fake = fixture("2025-06-18");
        let (a, b) = (fake.dir.path().join("a"), fake.dir.path().join("b"));
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        let flag = Flag::new(false);
        let called = |directory: &Path| {
            let launch = Launch {
                directory: Some(directory),
                ..fake.launch()
            };
            let (arguments, until) = (Map::new(), (fake.until(), &flag));
            (fake.servers)
                .call("fake", &launch, ("echo", &arguments), until)
                .unwrap();
        };
        // The same directory keeps the server; another starts it again.
        called(&a);
        called(&a);
        called(&b);
        let methods = fake.methods();
        assert_eq!(methods.iter().filter(|m| *m == "initialize").count(), 2);
    }

    #[test]
    fn a_call_that_times_out_or_is_cancelled_tells_the_server() {
        let fake = fixture("2025-06-18");
        // The server moves the clock an hour and never answers.
        assert_eq!(fake.call("slow"), Err(Failure::Timeout));
        // A call cancelled before it goes is not sent.
        // Read whole, as the server may be writing a line.
        let received = fake.dir.path().join("received");
        let calls = || {
            let text = fs::read_to_string(&received).unwrap();
            text.matches(r#""method":"tools/call""#).count()
        };
        let flag = Flag::new(true);
        assert_eq!(
            fake.call_with("slow", &flag).err(),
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
        // The server reads one line at a time: once it read the second
        // notice, it moved the clock for the second `slow`, and the next
        // call's deadline comes after that.
        assert!(until(|| cancelled().len() >= 2), "no second notice");
        // The server goes on.
        assert_eq!(fake.call("echo").unwrap().0, r#"{"a":[1]}"#);
        assert_eq!(
            cancelled(),
            [
                (json!(2), json!("timed out")),
                (json!(3), json!("cancelled by the user"))
            ]
        );
    }

    #[test]
    fn a_server_of_another_version_is_refused() {
        let fake = fixture("1999-01-01");
        let Err(Failure::Failed(why)) = fake.tools() else {
            panic!("refused")
        };
        assert_eq!(
            why,
            "it speaks MCP \"1999-01-01\"; lh speaks 2025-11-25, 2025-06-18, 2025-03-26, 2024-11-05"
        );
    }

    #[test]
    fn a_server_that_does_not_start_says_why() {
        let fake = fixture("2025-06-18");
        let launch = Launch {
            program: Path::new("/nonexistent/server"),
            ..fake.launch()
        };
        let flag = Flag::new(false);
        let tools = fake
            .servers
            .tools("fake", &launch, true, (fake.until(), &flag));
        let Err(Failure::Failed(why)) = tools else {
            panic!("no server")
        };
        assert!(
            why.starts_with("/nonexistent/server did not start: "),
            "{why}"
        );
    }
}
