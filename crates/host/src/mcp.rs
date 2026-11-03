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
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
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
#[derive(Debug)]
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
    ) -> Result<Arc<[Tool]>, Failure> {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(stop) = stopped(&self.clock, until) {
            return Err(stop);
        }
        let server = self.ready(&mut running, name, launch, until)?;
        if fresh || server.tools.is_none() {
            server.tools = Some(server.list(until)?.into());
        }
        if let Some(stop) = stopped(&self.clock, until) {
            return Err(stop);
        }
        Ok(Arc::clone(server.tools.as_ref().expect("listed")))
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
    tools: Option<Arc<[Tool]>>,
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
        let (sender, incoming) = mpsc::sync_channel(QUEUE);
        let (writer, lines) = mpsc::sync_channel(QUEUE);
        // Own the child before any helper can fail. Every partial start then
        // follows the same group cleanup and reap path as an initialized one.
        let mut server = Self {
            name: name.into(),
            launch: launch.settings(),
            child: Some(command.spawn().map_err(|error| {
                Failure::Failed(format!(
                    "{} did not start: {error}",
                    launch.program.display()
                ))
            })?),
            exit: None,
            writer: Some(writer),
            incoming,
            next: 0,
            tools: None,
            dead: false,
            logged: launch.logs.is_some(),
            clock: clock.clone(),
        };
        let (stdin, stdout, stderr) = {
            let child = server.child.as_mut().expect("started");
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        };
        let (stdin, stdout) = (stdin.expect("piped stdin"), stdout.expect("piped stdout"));
        if let (Some(logs), Some(stderr)) = (launch.logs, stderr) {
            let log = (logs.file(&log(name), Open::Either)).ok();
            server.helper("stderr", move || keep(stderr, log))?;
        }
        server.helper("reader", move || read(stdout, &sender))?;
        server.helper("writer", move || write(stdin, &lines))?;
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
    /// Start one named I/O helper while this server already owns cleanup.
    fn helper(&self, role: &str, task: impl FnOnce() + Send + 'static) -> Result<(), Failure> {
        let failed = |error: std::io::Error| {
            Failure::Failed(format!("could not start its {role} helper: {error}"))
        };
        #[cfg(test)]
        if tests::helper_failure(
            role,
            self.child.as_ref().expect("unreaped").id() as libc::pid_t,
        ) {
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
    /// pass on.
    fn list(&mut self, until: (Instant, &Flag)) -> Result<Vec<Tool>, Failure> {
        let (mut tools, mut cursor) = (Vec::new(), None);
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
                let description = match tool.remove("description") {
                    Some(Value::String(description)) => description,
                    _ => String::new(),
                };
                tools.push(Tool {
                    name,
                    description,
                    input_schema: tool.remove("inputSchema").unwrap_or_else(|| json!({})),
                    output_schema: tool.remove("outputSchema"),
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
            let answer = match self.incoming.recv_timeout(Duration::from_millis(5)) {
                Ok(Incoming::Messages { messages, batch }) => {
                    self.answer(messages, batch, Some(&id))
                }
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
/// group and exact leader, then reaps each leader. Until reap, each leader
/// reserves its original group's ID even if it moved; stopping again only
/// says how it exited. The grace sleeps on the clock, so a test clock passes
/// it at once.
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
        // The unreaped leader can leave its original group; kill that exact
        // child too, never whichever group it joined.
        let _ = child.kill();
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
/// first line.
pub fn listing<'a>(tools: impl IntoIterator<Item = &'a Tool>) -> String {
    let line = |tool: &Tool| match tool.description.lines().next().map(str::trim) {
        Some(first) if !first.is_empty() => {
            format!("{}: {}\n", tool.name, text::prefix(first, 512))
        }
        _ => format!("{}\n", tool.name),
    };
    let text: String = tools.into_iter().map(line).collect();
    match text.is_empty() {
        true => "the server lists no tools\n".into(),
        false => text,
    }
}
/// One tool as the model reads it: its whole description, then its schemas.
pub fn describe(tool: &Tool) -> String {
    let mut out = Render::default();
    out.text(&tool.name);
    out.text("\n");
    if !tool.description.is_empty() {
        out.text(tool.description.trim_end());
        out.text("\n");
    }
    out.text("\ninputSchema: ");
    out.pretty(&tool.input_schema);
    out.text("\n");
    if !out.full()
        && let Some(schema) = &tool.output_schema
    {
        out.text("\noutputSchema: ");
        out.pretty(schema);
        out.text("\n");
    }
    out.finish()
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
        ) -> Result<Arc<[Tool]>, Failure> {
            (self.servers).tools("fake", launch, fresh, until)
        }
        fn tools(&self) -> Result<Arc<[Tool]>, Failure> {
            self.tools_in(&self.launch(), true, (self.until(), &Flag::new(false)))
        }
        /// How many tools the server lists as `PAGES,TOOLS` of them.
        fn listed(&self, list: &str) -> Result<usize, Failure> {
            let launch = self.with(&[("LH_TEST_MCP_LIST", list)]);
            let tools = self.tools_in(&launch, true, (self.until(), &Flag::new(false)));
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
            &first[2].input_schema,
            &cached[2].input_schema
        ));
        assert_eq!(fake.methods(), methods, "cache reads must not list again");
        // A cached catalog does not bypass cancellation or deadlines.
        let cancelled = fake.tools_in(&fake.launch(), false, (fake.until(), &Flag::new(true)));
        assert_eq!(cancelled.err(), Some(Failure::Cancelled));
        let late = fake.tools_in(&fake.launch(), false, (fake.clock.now(), &flag));
        assert_eq!(late.err(), Some(Failure::Timeout));
        let fresh = fake.tools().unwrap();
        assert!(!Arc::ptr_eq(&first, &fresh));
        assert_eq!(first[2].input_schema, fresh[2].input_schema);
        assert_eq!(first[2].output_schema, fresh[2].output_schema);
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
        let listed = listing(tools.iter());
        assert!(listed.starts_with("echo: Gives its arguments back.\nfail: Fails.\nstructured\n"));
        assert_eq!(listing(&[]), "the server lists no tools\n");
        let described = describe(&tools[2]);
        assert!(described.starts_with("structured\n\ninputSchema: {"));
        assert!(described.contains("\noutputSchema: {"));
        assert!(!describe(&tools[0]).contains("outputSchema"));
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
        // Its stderr reaches the log once the pipe drains.
        let log = fake.dir.path().join("mcp-fake.log");
        let logged = || {
            fs::read_to_string(&log)
                .unwrap_or_default()
                .contains("crashing on purpose")
        };
        assert!(until(logged), "no stderr in the log");
        // Reaped, it has no process left to signal, so dropping it, as
        // starting it again would, only says how it exited.
        let mut server = fake.servers.running.lock().unwrap().remove("fake").unwrap();
        assert!(server.child.is_none());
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
        let pid = running["fake"].child.as_ref().unwrap().id() as libc::pid_t;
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
    fn bounded_rendering_preserves_small_content_and_schema_formatting() {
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
        };
        let described = "example\nOne line.\nNext line.\n\ninputSchema: {\n  \"type\": \"object\"\n}\n\noutputSchema: {\n  \"type\": \"string\"\n}\n";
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
        let input_schema = result["structuredContent"].take();
        let tool = Tool {
            name: "large".into(),
            description: String::new(),
            input_schema,
            output_schema: None,
        };
        let description = describe(&tool);
        assert!(description.starts_with("large\n\ninputSchema: [\n  [\n"));
        for text in [text, description] {
            assert!(text.len() > 16 * 1024 * 1024);
            assert!(text.len() <= 16 * 1024 * 1024 + 4);
            assert!(text.capacity() <= 2 * (16 * 1024 * 1024 + 4));
            let run = captured(&mut io::sink(), &text);
            assert_eq!(
                (run.status, run.error),
                (Status::Limit, Some("OutputLimit"))
            );
            assert_eq!(run.total, 16 * 1024 * 1024);
        }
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
        assert!(matches!(
            incoming(message(OUTPUT_LIMIT)).as_slice(),
            [Ok(_)]
        ));
        let past = [Err("it sent a message past 16 MiB".to_owned())];
        assert_eq!(incoming(message(OUTPUT_LIMIT + 1)), past);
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
        // The server reads one line at a time: once it read the second
        // notice, it moved the clock for the second `slow`, and the next
        // call's deadline comes after that.
        assert!(until(|| cancelled().len() >= 2), "no second notice");
        // The server goes on.
        assert_eq!(fake.call("echo").unwrap().0, ECHO);
        let expected = [
            (json!(2), json!("timed out")),
            (json!(3), json!("cancelled by the user")),
        ];
        assert_eq!(cancelled(), expected);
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
}
