#![allow(dead_code)]
use serde_json::{Value, json};
use std::{
    fs,
    io::{ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{self, Command, Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// A new private directory in the system's temporary directory, removed with
/// everything in it on drop.
pub struct TempDir(PathBuf);
impl TempDir {
    pub fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
pub fn tempdir() -> TempDir {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    loop {
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let name = format!("lh-test-{}-{count}", process::id());
        let path = std::env::temp_dir().join(name);
        // A directory left by a killed run with the same process ID is skipped.
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            result => {
                result.unwrap();
                return TempDir(path);
            }
        }
    }
}

pub struct Captured {
    pub head: String,
    pub body: Vec<u8>,
}
/// How long a test waits for a program that should already be done. Only a
/// hung program ever reaches it, so it can be long.
pub const HANG: Duration = Duration::from_secs(60);

/// A server that answers each request with the next reply. Dropped, it stops
/// waiting for requests that will not come.
pub struct Peer {
    pub url: String,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Vec<Captured>>>,
}
impl Peer {
    pub fn start(replies: Vec<Vec<u8>>) -> Self {
        Self::serve(replies.len(), move |n, stream| {
            let _ = stream.write_all(&replies[n]);
        })
    }
    /// Takes up to `count` connections, and has `answer` reply to each
    /// connection's request, given its number.
    pub fn serve(
        count: usize,
        mut answer: impl FnMut(usize, &mut TcpStream) + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            let mut captured = Vec::new();
            for n in 0..count {
                let deadline = Instant::now() + HANG;
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            if stopped.load(Ordering::Relaxed) {
                                return captured;
                            }
                            assert!(Instant::now() < deadline, "peer timed out");
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(e) => panic!("{e}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                captured.push(read_request(&mut stream));
                answer(n, &mut stream);
            }
            captured
        });
        Self {
            url,
            stop,
            thread: Some(thread),
        }
    }
    /// The requests, once every reply went out.
    pub fn finish(mut self) -> Vec<Captured> {
        self.thread.take().unwrap().join().unwrap()
    }
    /// The requests so far, for a client that is done.
    pub fn stop(mut self) -> Vec<Captured> {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap()
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
/// The next connection to `listener`.
pub fn accept(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + HANG;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                return stream;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "no connection");
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("{e}"),
        }
    }
}
/// Runs `tick` until the client closes `stream`, as a client does that gives
/// up on a silent server once `tick` moved its clock far enough.
pub fn until_closed(stream: &mut TcpStream, mut tick: impl FnMut()) {
    stream
        .set_read_timeout(Some(Duration::from_millis(5)))
        .unwrap();
    let deadline = Instant::now() + HANG;
    let mut byte = [0];
    loop {
        tick();
        match stream.read(&mut byte) {
            Ok(0) => return,
            Ok(_) => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return,
        }
        assert!(Instant::now() < deadline, "the client never closed");
    }
}
pub fn read_request(stream: &mut impl Read) -> Captured {
    let mut bytes = Vec::new();
    let mut byte = [0];
    while !bytes.ends_with(b"\r\n\r\n") {
        assert!(bytes.len() < 16384);
        stream.read_exact(&mut byte).unwrap();
        bytes.push(byte[0]);
    }
    let head = String::from_utf8(bytes).unwrap();
    let len = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    assert!(len <= 4 * 1024 * 1024);
    let mut body = vec![0; len];
    stream.read_exact(&mut body).unwrap();
    Captured { head, body }
}
pub fn response(body: &str) -> Vec<u8> {
    format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).into_bytes()
}
/// The `lh` binary run in `dir`, with `HOME` and the XDG directories in it,
/// on the test clock that [`advance`] moves. `LH_BIN` names another build to
/// test, such as a port.
// Unit tests share this module but have no binary.
#[allow(clippy::option_env_unwrap)]
pub fn lh(dir: &Path) -> Command {
    let binary = match std::env::var_os("LH_BIN") {
        Some(binary) => binary,
        None => option_env!("CARGO_BIN_EXE_lh")
            .expect("an integration test")
            .into(),
    };
    let mut command = Command::new(binary);
    command
        .current_dir(dir)
        .env_remove("LH_BIN")
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("LH_CLOCK", clock(dir));
    command
}
/// The file of the test clock of every `lh` run in `dir`: how many
/// milliseconds the test moved it.
pub fn clock(dir: &Path) -> PathBuf {
    dir.join("test-clock")
}
/// Moves the test clock of every `lh` run in `dir` forward by `by`. The new
/// time goes in whole: written beside, then renamed over.
pub fn advance(dir: &Path, by: Duration) {
    let file = clock(dir);
    let moved: u64 = fs::read_to_string(&file).map_or(0, |text| text.trim().parse().unwrap());
    let next = dir.join("test-clock.next");
    fs::write(&next, (moved + by.as_millis() as u64).to_string()).unwrap();
    fs::rename(next, file).unwrap();
}
pub fn write(path: &Path, value: impl serde::Serialize) {
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}
/// The JSON lines of a file.
pub fn records(path: &Path) -> Vec<Value> {
    (fs::read_to_string(path).unwrap().lines())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}
/// A chat completions stream: the text "finished", or `calls`.
pub fn chat(calls: Option<Value>) -> String {
    let (delta, reason) = match calls {
        Some(calls) => (json!({"tool_calls":calls}), "tool_calls"),
        None => (json!({"content":"finished"}), "stop"),
    };
    events(&[json!({"choices":[{"index":0,"delta":delta,"finish_reason":reason}]})])
        + "data: [DONE]\n\n"
}
pub fn events(values: &[Value]) -> String {
    values
        .iter()
        .map(|value| format!("data: {value}\n\n"))
        .collect()
}
/// A chat completions tool call to shell `command`.
pub fn call(index: usize, id: &str, command: &str) -> Value {
    json!({"index":index,"id":id,"type":"function","function":{"name":"shell","arguments":serde_json::to_string(&json!({"command":command})).unwrap()}})
}
/// An OpenAI responses stream: the text "finished", or `calls`.
pub fn responses(calls: Option<Value>) -> String {
    let mut values = vec![json!({"type":"response.created","response":{"id":"response-fixture"}})];
    let mut items = if let Some(calls) = calls {
        calls.as_array().unwrap().iter().enumerate().map(|(i,c)|json!({"type":"function_call","id":format!("item-{i}"),"call_id":c["id"],"name":c["function"]["name"],"arguments":c["function"]["arguments"],"status":"completed"})).collect::<Vec<_>>()
    } else {
        vec![
            json!({"type":"message","id":"message-fixture","role":"assistant","status":"completed","content":[{"type":"output_text","text":"finished"}]}),
        ]
    };
    items.insert(0, json!({"type":"reasoning","id":"reasoning-fixture","encrypted_content":"opaque-synthetic-reasoning","summary":[]}));
    for (i, item) in items.iter().enumerate() {
        let mut added = item.clone();
        if added["type"] == "function_call" {
            added["arguments"] = "".into();
        }
        values.push(json!({"type":"response.output_item.added","output_index":i,"item":added}));
        values.push(json!({"type":"response.output_item.done","output_index":i,"item":item}));
    }
    values.push(
        json!({"type":"response.completed","response":{"id":"response-fixture","output":items}}),
    );
    events(&values)
}
/// The stream of `wire`: the text "finished", or `calls`.
pub fn stream(wire: &str, calls: Option<Value>) -> String {
    if wire == "chat_completions" {
        chat(calls)
    } else {
        responses(calls)
    }
}
/// The JSON body of a request.
pub fn body(captured: &Captured) -> Value {
    serde_json::from_slice(&captured.body).unwrap()
}
/// Each request extends the one before: the same fields, and more messages.
pub fn assert_prefix_stable(wire: &str, requests: &[Captured]) {
    let key = if wire == "chat_completions" {
        "messages"
    } else {
        "input"
    };
    for pair in requests.windows(2) {
        let (mut before, mut after) = (body(&pair[0]), body(&pair[1]));
        let (old, new) = (before[key].take(), after[key].take());
        let (old, new) = (old.as_array().unwrap(), new.as_array().unwrap());
        assert!(new.len() > old.len() && new.starts_with(old), "{wire}");
        assert_eq!(before, after, "{wire}");
    }
    if wire == "openai_responses" {
        assert!(body(&requests[0])["prompt_cache_key"].is_string());
    }
}
/// Convert a flat, single-model test configuration into the profile schema:
/// provider fields move into the `fixture` profile, everything else stays
/// shared. Tests may still pass one-profile configurations this way.
/// Retry delays default to 1 ms.
pub fn config(value: Value) -> Value {
    let mut map = value.as_object().unwrap().clone();
    map.remove("version");
    // Retries and continuations must not slow the suite down.
    map.entry("retry_base_ms").or_insert(1.into());
    let mut profile = serde_json::Map::new();
    for key in [
        "endpoint",
        "model",
        "wire",
        "api_key_command",
        "auth_dir",
        "max_tokens",
        "reasoning_effort",
        "reasoning_efforts",
        "cost",
        "context_tokens",
        "compact_threshold",
        "extra_body",
        "media",
    ] {
        if let Some(field) = map.remove(key) {
            profile.insert(key.into(), field);
        }
    }
    map.insert("profiles".into(), json!({"fixture": profile}));
    Value::Object(map)
}

/// A small seeded generator (SplitMix64): one seed, one sequence, on every
/// machine.
pub struct Rng(u64);
impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    /// A number in `0..n`; `n` must not be 0.
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    /// A number in `range`.
    pub fn range(&mut self, range: std::ops::RangeInclusive<usize>) -> usize {
        range.start() + self.below(range.end() - range.start() + 1)
    }
    /// True `percent` times in a hundred.
    pub fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
    /// Up to `most` random bytes.
    pub fn bytes(&mut self, most: usize) -> Vec<u8> {
        (0..self.below(most + 1))
            .map(|_| self.next() as u8)
            .collect()
    }
    /// `bytes` cut into pieces of 1 to `most` bytes.
    pub fn split<'a>(&mut self, bytes: &'a [u8], most: usize) -> Vec<&'a [u8]> {
        let mut pieces = Vec::new();
        let mut rest = bytes;
        while !rest.is_empty() {
            let (piece, after) = rest.split_at(self.range(1..=most).min(rest.len()));
            pieces.push(piece);
            rest = after;
        }
        pieces
    }
    /// `bytes` with a few bytes changed, dropped, or added.
    pub fn mutate(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut bytes = bytes.to_vec();
        for _ in 0..self.range(1..=4) {
            let at = self.below(bytes.len() + 1);
            match self.below(3) {
                0 if at < bytes.len() => bytes[at] = self.next() as u8,
                1 if at < bytes.len() => {
                    bytes.remove(at);
                }
                _ => bytes.insert(at, *self.pick(b"\0\n\r:{}[]\",\\ az09\xff\xc3")),
            }
        }
        bytes
    }
}

/// A reader that hands out `bytes` in pieces of random size, as a network
/// does.
pub struct Pieces<'a> {
    bytes: &'a [u8],
    rng: Rng,
    most: usize,
}
impl<'a> Pieces<'a> {
    pub fn new(bytes: &'a [u8], rng: &mut Rng) -> Self {
        let most = *rng.pick(&[1, 2, 7, 64, 4096]);
        Self {
            bytes,
            rng: Rng::new(rng.next()),
            most,
        }
    }
}
impl Read for Pieces<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let count = self
            .rng
            .range(1..=self.most)
            .min(buf.len())
            .min(self.bytes.len());
        buf[..count].copy_from_slice(&self.bytes[..count]);
        self.bytes = &self.bytes[count..];
        Ok(count)
    }
}

/// Runs `case` once per seed: seeds `0..runs` by default, so every run tries
/// the same cases. `LH_SEED=n` replays one seed; `LH_RUNS=n` tries `n` times
/// `runs` new ones. A failing case names its seed.
pub fn fuzz(runs: u64, case: impl Fn(&mut Rng)) {
    let number = |name| {
        let value = std::env::var(name).ok()?;
        Some(
            value
                .parse::<u64>()
                .unwrap_or_else(|_| panic!("{name}={value}")),
        )
    };
    let seeds: Vec<u64> = match (number("LH_SEED"), number("LH_RUNS")) {
        (Some(seed), _) => vec![seed],
        (None, Some(times)) => {
            use std::hash::{BuildHasher, Hasher};
            let start = std::collections::hash_map::RandomState::new()
                .build_hasher()
                .finish();
            (0..runs * times)
                .map(|run| start.wrapping_add(run))
                .collect()
        }
        (None, None) => (0..runs).collect(),
    };
    for seed in seeds {
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| case(&mut Rng::new(seed))));
        if let Err(panic) = result {
            let name = thread::current().name().unwrap_or("").to_owned();
            eprintln!("replay: LH_SEED={seed} cargo test {name}");
            std::panic::resume_unwind(panic);
        }
    }
}

pub fn succeeded(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
pub fn output(command: &mut Command) -> Output {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Drained as it comes, so a full pipe never stalls the child.
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            pipe.unwrap().read_to_end(&mut bytes).unwrap();
            bytes
        })
    };
    let stdout = drain(child.stdout.take().map(|p| Box::new(p) as _));
    let stderr = drain(child.stderr.take().map(|p| Box::new(p) as _));
    let deadline = Instant::now() + HANG;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            break None;
        }
        thread::sleep(Duration::from_millis(5));
    };
    let output = Output {
        status: status.unwrap_or_else(|| child.wait().unwrap()),
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
    };
    assert!(status.is_some(), "child timeout: {output:?}");
    output
}
