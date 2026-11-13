//! Test support for every lh crate: temporary roots, a loopback provider,
//! the streams each wire sends, the `lh` binary on a test clock, a fake MCP
//! server, and seeded cases that print the command replaying a failure.
//! It depends on no lh crate, so a crate's unit tests can use it without
//! a second copy of the crate under test.
#![cfg(unix)]
#![deny(unreachable_pub, clippy::pub_use)]
use serde_json::{Value, json};
use std::{
    fs,
    io::{ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{self, Command, Output, Stdio},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// A new private directory, removed with everything in it on drop. On macOS
/// it is under `/tmp`, not the per-user temporary directory: a runtime socket
/// under `/var/folders/…` passes the 104 bytes a socket path may take.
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
#[cfg(target_os = "macos")]
type Mode = u16;
#[cfg(not(target_os = "macos"))]
type Mode = u32;
unsafe extern "C" {
    fn umask(mask: Mode) -> Mode;
}
/// Every file a test makes is private, as lh makes its own, whatever umask
/// the test process inherited: lh refuses a session file others can read.
fn private_umask() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: umask takes a plain mode, reads and writes no memory, and
    // cannot fail; it only narrows what later files and directories allow.
    ONCE.call_once(|| unsafe {
        umask(0o077);
    });
}
pub fn tempdir() -> TempDir {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    private_umask();
    loop {
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let name = format!("lh-t-{}-{count}", process::id());
        let root = match cfg!(target_os = "macos") {
            true => PathBuf::from("/tmp"),
            false => std::env::temp_dir(),
        };
        let path = root.join(name);
        // A directory left by a killed run with the same process ID is skipped.
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            result => {
                result.unwrap();
                // macOS resolves /tmp to /private/tmp, and the binary reports
                // resolved paths, so the test's own paths are resolved too.
                let path = fs::canonicalize(&path).unwrap();
                return TempDir(path);
            }
        }
    }
}

pub struct Captured {
    pub head: String,
    pub body: Vec<u8>,
}
/// How long a test waits for a program that should be done. Only a hung
/// program reaches it, so it costs a failing run and nothing else. It is well
/// under the gate's smallest window that runs these tests, so a hung test fails
/// and names itself before the window kills the run.
pub const HANG: Duration = Duration::from_secs(8);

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
                let mut taken = None;
                let came = until(|| match listener.accept() {
                    Ok((stream, _)) => {
                        taken = Some(stream);
                        true
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => stopped.load(Ordering::Relaxed),
                    Err(e) => panic!("{e}"),
                });
                let Some(mut stream) = taken else {
                    assert!(came, "peer timed out");
                    return captured;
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
        (self.taken())
            .map(|reader| reader.join().unwrap())
            .unwrap_or_default()
    }
    /// The requests so far, for a client that is done.
    pub fn stop(mut self) -> Vec<Captured> {
        self.stop.store(true, Ordering::Relaxed);
        (self.taken())
            .map(|reader| reader.join().unwrap())
            .unwrap_or_default()
    }
    /// The reader, once it stopped or the hang bound passed. A test that
    /// failed leaves its handler waiting for a gate that never opens, and a
    /// failed test must report, not hang: a reader still going stays with the
    /// process, and the requests it took are not here to read.
    fn taken(&mut self) -> Option<JoinHandle<Vec<Captured>>> {
        let reader = self.thread.take()?;
        until(|| reader.is_finished()).then_some(reader)
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // A reader that failed is the test's own failure to report, and a
        // panic here would abort the run instead of naming it.
        if let Some(reader) = self.taken() {
            let _ = reader.join();
        }
    }
}
pub fn accept(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let mut taken = None;
    let came = until(|| match listener.accept() {
        Ok((stream, _)) => {
            taken = Some(stream);
            true
        }
        Err(e) if e.kind() == ErrorKind::WouldBlock => false,
        Err(e) => panic!("{e}"),
    });
    assert!(came, "no connection");
    let stream = taken.unwrap();
    stream.set_nonblocking(false).unwrap();
    stream
}
/// Whether `done` came true within the hang bound. Every wait of a test is
/// this one, on the thing itself: between looks it rests 5 ms, the one place
/// a test lets real time pass, and it never waits for time as such.
pub fn until(mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + HANG;
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
    true
}
/// What `thread` returned, once it ended within the hang bound: a thread that
/// reads a pipe a stray process still holds fails the test rather than holding
/// it.
pub fn joined<T>(thread: JoinHandle<T>) -> T {
    assert!(until(|| thread.is_finished()), "a thread never ended");
    thread.join().unwrap()
}
/// The exit code of `child`, waiting up to the hang bound, then killing it.
pub fn exited(child: &mut process::Child) -> Option<i32> {
    until(|| !matches!(child.try_wait(), Ok(None)));
    let _ = child.kill();
    child.wait().unwrap().code()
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
/// The private runtime's socket under `root`. Its name carries the build tag,
/// so a test finds it instead of spelling one.
pub fn runtime_socket(root: &Path) -> Option<PathBuf> {
    fs::read_dir(root.join("state/lh"))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("runtime") && name.ends_with(".sock"))
        })
}
/// The `lh` binary run in `dir`, with `HOME` and the XDG directories in it,
/// on the test clock that [`advance`] moves: `built`, the test's own build,
/// unless `LH_BIN` names another, such as the release one.
pub fn lh(built: &str, dir: &Path) -> Command {
    let binary = std::env::var_os("LH_BIN").unwrap_or_else(|| built.into());
    let mut command = Command::new(binary);
    command
        .current_dir(dir)
        .env_remove("LH_BIN")
        .env_remove("TMUX")
        // Colors depend on these alone; a test that needs one sets it.
        .env_remove("NO_COLOR")
        .env_remove("COLORTERM")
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
pub fn write(path: &Path, value: impl std::borrow::Borrow<Value>) {
    fs::write(path, serde_json::to_vec(value.borrow()).unwrap()).unwrap();
}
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
/// Events named after their type, as Claude sends them.
pub fn named(values: &[Value]) -> String {
    (values.iter())
        .map(|value| match value["type"].as_str() {
            Some(name) => format!("event: {name}\ndata: {value}\n\n"),
            None => format!("data: {value}\n\n"),
        })
        .collect()
}
/// A Claude stream that thinks, then says "finished" or makes chat's
/// `calls`.
pub fn anthropic(calls: Option<Value>) -> String {
    let mut values = vec![
        json!({"type":"message_start","message":{"id":"msg-fixture","type":"message","role":"assistant","content":[],"usage":{"input_tokens":3,"output_tokens":1}}}),
    ];
    let mut blocks = vec![(
        json!({"type":"thinking","thinking":"","signature":""}),
        json!({"type":"signature_delta","signature":"synthetic-signature"}),
    )];
    let reason = match calls {
        Some(calls) => {
            for call in calls.as_array().unwrap() {
                let start = json!({"type":"tool_use","id":call["id"],"name":call["function"]["name"],"input":{}});
                let input = call["function"]["arguments"].clone();
                blocks.push((
                    start,
                    json!({"type":"input_json_delta","partial_json":input}),
                ));
            }
            "tool_use"
        }
        None => {
            let delta = json!({"type":"text_delta","text":"finished"});
            blocks.push((json!({"type":"text","text":""}), delta));
            "end_turn"
        }
    };
    for (index, (start, delta)) in blocks.into_iter().enumerate() {
        values.push(json!({"type":"content_block_start","index":index,"content_block":start}));
        values.push(json!({"type":"content_block_delta","index":index,"delta":delta}));
        values.push(json!({"type":"content_block_stop","index":index}));
    }
    values.push(
        json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":2}}),
    );
    values.push(json!({"type":"message_stop"}));
    named(&values)
}
/// The stream of `wire`: the text "finished", or `calls`.
pub fn stream(wire: &str, calls: Option<Value>) -> String {
    match wire {
        "chat_completions" => chat(calls),
        "anthropic_messages" => anthropic(calls),
        _ => responses(calls),
    }
}
pub fn body(captured: &Captured) -> Value {
    serde_json::from_slice(&captured.body).unwrap()
}
/// Each request extends the one before: the same fields, and more messages.
pub fn assert_prefix_stable(wire: &str, requests: &[Captured]) {
    let key = match wire {
        "openai_responses" => "input",
        _ => "messages",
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
    // Both cache markers stay as they were, as checked above.
    if wire == "anthropic_messages" {
        assert!(body(&requests[0])["cache_control"].is_object());
    }
}
/// Convert a flat, single-model test configuration into the profile schema:
/// provider fields move into the `fixture` profile, everything else stays
/// shared. Tests may still pass one-profile configurations this way.
pub fn config(value: Value) -> Value {
    let mut map = value.as_object().unwrap().clone();
    map.remove("version");
    let mut profile = serde_json::Map::new();
    for key in [
        "endpoint",
        "model",
        "wire",
        "api_key_command",
        "max_tokens",
        "cache_ttl",
        "reasoning_effort",
        "reasoning_efforts",
        "cost",
        "context_tokens",
        "compact_threshold",
        "compact_reserve",
        "extra_body",
        "media",
        "mcp",
        "rules",
        "shell",
    ] {
        if let Some(field) = map.remove(key) {
            profile.insert(key.into(), field);
        }
    }
    map.insert("profiles".into(), json!({"fixture": profile}));
    Value::Object(map)
}

/// A profile's `shell` command that prints `words`, a JSON array of
/// strings, one per line: the shell a new session starts with.
pub fn shell(words: &Value) -> Value {
    let quote = |word: &Value| format!("'{}'", word.as_str().unwrap().replace('\'', r"'\''"));
    let words: Vec<String> = words.as_array().unwrap().iter().map(quote).collect();
    Value::String(format!("printf '%s\\n' {}", words.join(" ")))
}

/// The fixtures' `shell` command: commands run in the directory lh runs in,
/// through the POSIX shell, so a machine without bash runs them too.
pub fn sh() -> Value {
    Value::String(r#"printf '%s\n' env -C "$PWD" /bin/sh -c"#.into())
}

/// A small seeded generator (SplitMix64): one seed, one sequence, on every
/// machine.
pub struct Rng(u64);
impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }
    /// The next number: never ends, so it is no `Iterator`.
    #[allow(clippy::should_implement_trait)]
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

/// The seeds a run tries: `0..runs` by default, `LH_SEED=n` for one replay,
/// or `runs * n` new ones under `LH_RUNS=n`.
fn seeds(runs: u64) -> Vec<u64> {
    let number = |name| {
        let value = std::env::var(name).ok()?;
        Some(
            value
                .parse::<u64>()
                .unwrap_or_else(|_| panic!("{name}={value}")),
        )
    };
    match (number("LH_SEED"), number("LH_RUNS")) {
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
    }
}
/// The test target a seeded case runs in, for the line that replays it:
/// [`fuzz!`] and [`fuzz_parallel!`] fill it in where they are called.
pub struct Caller {
    pub package: &'static str,
    pub krate: &'static str,
}
impl Caller {
    /// Prints the whole command that runs the failing case again: its
    /// package, its test target, and the test's exact name, whichever thread
    /// runs the case.
    fn replay(&self, seed: u64, name: &str) {
        let target = match self.krate == self.package.replace('-', "_") {
            true => "--lib".to_owned(),
            false => format!("--test {}", self.krate),
        };
        let package = self.package;
        eprintln!("replay: LH_SEED={seed} cargo test -p {package} {target} -- --exact {name}");
    }
}
/// Runs a seeded case once per seed, in this thread: seeds `0..runs` by
/// default, so every run tries the same cases. `LH_SEED=n` replays one seed;
/// `LH_RUNS=n` tries `n` times `runs` new ones. A failing case prints the
/// command that replays it.
#[macro_export]
macro_rules! fuzz {
    ($runs:expr, $case:expr $(,)?) => {
        $crate::fuzz_in(
            $crate::Caller {
                package: env!("CARGO_PKG_NAME"),
                krate: env!("CARGO_CRATE_NAME"),
            },
            $runs,
            $case,
        )
    };
}
/// [`fuzz!`], with the seeds spread over separate threads. Only for a case
/// that shares nothing with the others: each owns its directory, its peer
/// and its clock. A failure is reported once, with the seed that replays it,
/// after the cases already running finish.
#[macro_export]
macro_rules! fuzz_parallel {
    ($runs:expr, $case:expr $(,)?) => {
        $crate::fuzz_parallel_in(
            $crate::Caller {
                package: env!("CARGO_PKG_NAME"),
                krate: env!("CARGO_CRATE_NAME"),
            },
            $runs,
            $case,
        )
    };
}
/// [`fuzz!`] for `caller`.
pub fn fuzz_in(caller: Caller, runs: u64, case: impl Fn(&mut Rng)) {
    let name = thread::current().name().unwrap_or("").to_owned();
    for seed in seeds(runs) {
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| case(&mut Rng::new(seed))));
        if let Err(panic) = result {
            caller.replay(seed, &name);
            std::panic::resume_unwind(panic);
        }
    }
}
/// [`fuzz_parallel!`] for `caller`.
pub fn fuzz_parallel_in(caller: Caller, runs: u64, case: impl Fn(&mut Rng) + Sync) {
    let seeds = seeds(runs);
    // The runner is already busy with other tests, and every case starts real
    // processes, so leave threads for them.
    let most = thread::available_parallelism().map_or(1, |count| count.get());
    let workers = seeds.len().min(most).min(8);
    let name = thread::current().name().unwrap_or("").to_owned();
    let failed = Mutex::new(None);
    thread::scope(|scope| {
        for worker in 0..workers {
            let (case, seeds, name, failed, caller) = (&case, &seeds, &name, &failed, &caller);
            scope.spawn(move || {
                for seed in seeds.iter().skip(worker).step_by(workers) {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        case(&mut Rng::new(*seed))
                    }));
                    if let Err(panic) = result {
                        caller.replay(*seed, name);
                        failed.lock().unwrap().get_or_insert(panic);
                    }
                }
            });
        }
    });
    if let Some(panic) = failed.into_inner().unwrap() {
        std::panic::resume_unwind(panic);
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
    collect(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    )
}
/// `output` of a `child` spawned with piped stdout and stderr.
pub fn collect(mut child: process::Child) -> Output {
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
    let mut status = None;
    if !until(|| {
        status = child.try_wait().unwrap();
        status.is_some()
    }) {
        let _ = child.kill();
    }
    let output = Output {
        status: status.unwrap_or_else(|| child.wait().unwrap()),
        stdout: joined(stdout),
        stderr: joined(stderr),
    };
    assert!(status.is_some(), "child timeout: {output:?}");
    output
}

/// The bash the tests that need one run: `LH_TEST_SHELL` names it, or `PATH`
/// finds it. A machine without one has `None`, and those tests skip with the
/// reason; no other test needs bash.
pub fn bash() -> Option<&'static Path> {
    static BASH: OnceLock<Option<PathBuf>> = OnceLock::new();
    let found = BASH.get_or_init(|| {
        let named = std::env::var_os("LH_TEST_SHELL").map(PathBuf::from);
        named.or_else(|| {
            let path = std::env::var_os("PATH")?;
            std::env::split_paths(&path)
                .map(|dir| dir.join("bash"))
                .find(|program| program.is_file())
        })
    });
    found.as_deref()
}

/// The command of a fake MCP server: this test binary again, running only
/// the test `test`, which calls [`mcp_server`]. It logs each line it reads
/// to `log`, moves the test clock in `clock`, and answers `initialize` with
/// `version`.
pub fn mcp_command(test: &str, log: &Path, clock: &Path, version: &str) -> Vec<String> {
    let script = r#"LH_TEST_MCP="$1" LH_CLOCK="$2" LH_TEST_MCP_VERSION="$3" exec "$0" --exact "$4" -q --test-threads=1 3>&1 >/dev/null"#;
    let exe = std::env::current_exe().unwrap();
    let path = |path: &Path| path.to_str().unwrap().to_owned();
    let args = [
        path(&exe),
        path(log),
        path(clock),
        version.into(),
        test.into(),
    ];
    ["/bin/sh".into(), "-c".into(), script.into()]
        .into_iter()
        .chain(args)
        .collect()
}
/// A fake MCP server over stdio, when `LH_TEST_MCP` names its log; else it
/// returns at once. Messages go out on descriptor 3, as the test harness
/// owns stdout. Its tools, over two pages: `echo` gives its arguments back,
/// `fail` is an error, `structured` has only structured content, `parts`
/// has parts other than text, `crash` exits, `slow` moves the clock an hour
/// and never answers, `ping` asks lh `ping` and `roots/list` and gives
/// back the answers, and `env` gives its environment as a JSON object.
/// Not listed: `flood` asks lh `ping` 10000 times between notifications
/// without reading, then answers; `burst` answers, sends 128 notifications,
/// and exits; `batch` sends a batch of notifications and one of requests,
/// gives back the line lh answers with, and answers in a batch with a
/// `ping`; `stubborn` makes it ignore TERM and its stdin closing, and
/// `deaf` makes it ignore both too and never answer. With
/// `LH_TEST_MCP_LIST` set to `PAGES,TOOLS`, the list is that many pages of
/// that many tools; with `LH_TEST_MCP_LIST_MS`, listing moves the clock that
/// many milliseconds; with `LH_TEST_MCP_NOISE` set to a count, it prints that
/// many lines that are not messages before it reads; with
/// `LH_TEST_MCP_LIST_CHANGED`, it sends `notifications/tools/list_changed`
/// before each list answer, and from the second list of its default one on it
/// lists `added` and no longer lists `fail`;
/// with `LH_TEST_MCP_FAT`, each tool `LH_TEST_MCP_LIST` makes has a 16 KiB
/// description and answers a call with its own name; with `LH_TEST_MCP_LIST_FAIL`,
/// listing answers with an error; with `LH_TEST_MCP_OVERSIZED`, it lists
/// `huge`, whose answer is 17 MiB, and `stale`, which answers an oversized
/// line for an older id first, and only that line with `LH_TEST_MCP_STALE_MS`
/// set, after moving the clock that many milliseconds; with
/// `LH_TEST_MCP_BIG_SCHEMA`, it lists `big`,
/// whose input and output schemas are 300 KiB; with `LH_TEST_MCP_INIT_PAD`
/// set to a byte count, its `initialize` answer carries that many bytes more.
pub fn mcp_server() {
    use std::{
        io::{BufRead, BufReader},
        os::fd::FromRawFd,
    };
    let Some(log) = std::env::var_os("LH_TEST_MCP") else {
        return;
    };
    // SAFETY: the command opens descriptor 3 for this process to write.
    let mut out = unsafe { fs::File::from_raw_fd(3) };
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap();
    let version = std::env::var("LH_TEST_MCP_VERSION").unwrap();
    let mut lines = BufReader::new(std::io::stdin()).lines();
    // Lines that are not JSON-RPC, before anything else: a banner.
    if let Some(count) = std::env::var("LH_TEST_MCP_NOISE")
        .ok()
        .and_then(|count| count.parse::<u32>().ok())
    {
        for _ in 0..count {
            writeln!(out, "starting up").unwrap();
        }
        out.flush().unwrap();
    }
    let mut send = |value: Value| {
        writeln!(out, "{value}").unwrap();
        out.flush().unwrap();
    };
    let tool = |name: &str, description: &str| json!({"name": name, "description": description, "inputSchema": {"type": "object"}});
    let list = std::env::var("LH_TEST_MCP_LIST").ok().map(|list| {
        let (pages, tools) = list.split_once(',').unwrap();
        (pages.parse::<u64>().unwrap(), tools.parse::<u64>().unwrap())
    });
    let move_clock = |by: u64| {
        let clock = PathBuf::from(std::env::var_os("LH_CLOCK").unwrap());
        let moved: u64 = fs::read_to_string(&clock).map_or(0, |text| text.trim().parse().unwrap());
        let next = clock.with_extension("next");
        fs::write(&next, (moved + by).to_string()).unwrap();
        fs::rename(next, clock).unwrap();
    };
    let mut stubborn = false;
    let mut lists = 0u32;
    // `signal(2)` from the C library std links; `SIGTERM` is 15 and
    // `SIG_IGN` is 1 on Linux and macOS alike.
    let ignore_term = || {
        unsafe extern "C" {
            fn signal(signal: i32, handler: usize) -> usize;
        }
        // SAFETY: ignoring a signal changes no memory.
        unsafe { signal(15, 1) };
    };
    while let Some(Ok(line)) = lines.next() {
        writeln!(log, "{line}").unwrap();
        let message: Value = serde_json::from_str(&line).unwrap();
        let id = message["id"].clone();
        let params = &message["params"];
        let method = message["method"].as_str().unwrap_or_default();
        if let Some(by) = std::env::var("LH_TEST_MCP_LIST_MS").ok()
            && method == "tools/list"
        {
            move_clock(by.parse().unwrap());
        }
        let result = match method {
            "initialize" => {
                let mut result = json!({"protocolVersion": version, "capabilities": {"tools": {}},
                    "serverInfo": {"name": "fake", "version": "1"}});
                let pad = std::env::var("LH_TEST_MCP_INIT_PAD")
                    .ok()
                    .and_then(|count| count.parse::<usize>().ok());
                if let Some(pad) = pad {
                    result["pad"] = "p".repeat(pad).into();
                }
                result
            }
            "tools/list" if std::env::var_os("LH_TEST_MCP_LIST_FAIL").is_some() => {
                send(json!({"jsonrpc": "2.0", "id": id,
                    "error": {"code": -32603, "message": "the list is not for you"}}));
                continue;
            }
            "tools/list" if list.is_some() => {
                let (pages, tools) = list.unwrap();
                let page: u64 = params["cursor"].as_str().map_or(0, |c| c.parse().unwrap());
                let fat = std::env::var_os("LH_TEST_MCP_FAT").is_some();
                let tools: Vec<_> = (0..tools)
                    .map(|n| {
                        let description = match fat {
                            // A short first line, which is all a listing shows,
                            // over a long one: a listing stays small as the
                            // catalog grows.
                            true => format!("d\n{}", "d".repeat(16 * 1024)),
                            false => String::new(),
                        };
                        tool(&format!("t{page}_{n}"), &description)
                    })
                    .collect();
                let mut result = json!({"tools": tools});
                if page + 1 < pages {
                    result["nextCursor"] = (page + 1).to_string().into();
                }
                result
            }
            "tools/list" if params["cursor"] == "2" => json!({"tools": [
                tool("parts", "Parts other than text."),
                tool("crash", "Exits."),
                tool("slow", "Never answers."),
                tool("ping", "Asks lh."),
                tool("env", "Gives its environment."),
            ]}),
            "tools/list" => {
                lists += 1;
                let mut result = json!({"tools": [
                    tool("echo", "Gives its arguments back.\nSecond line."),
                    tool("fail", "Fails."),
                    {"name": "structured", "inputSchema": {"type": "object"},
                        "outputSchema": {"type": "object"}},
                    tool("bad name!", "Not a name lh passes on."),
                ], "nextCursor": "2"});
                let tools = result["tools"].as_array_mut().unwrap();
                if lists > 1 && std::env::var_os("LH_TEST_MCP_LIST_CHANGED").is_some() {
                    tools.push(tool("added", "Added later."));
                    tools.retain(|tool| tool["name"] != "fail");
                }
                if std::env::var_os("LH_TEST_MCP_OVERSIZED").is_some() {
                    tools.push(tool("huge", "A huge answer."));
                    tools.push(tool("stale", "An old huge answer."));
                }
                if std::env::var_os("LH_TEST_MCP_BIG_SCHEMA").is_some() {
                    let schema = json!({"type": "object", "properties": {
                        "p": {"type": "string", "description": "s".repeat(300 * 1024)}
                    }});
                    tools.push(json!({"name": "big", "description": "Big schemas.",
                        "inputSchema": schema, "outputSchema": schema}));
                }
                result
            }
            "tools/call" => {
                if let Ok(raw) = std::env::var("LH_TEST_MCP_RESULT") {
                    let mut out = fs::OpenOptions::new()
                        .write(true)
                        .open("/dev/fd/3")
                        .unwrap();
                    writeln!(out, "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{raw}}}").unwrap();
                    out.flush().unwrap();
                    continue;
                }
                let text = |text: String| json!({"content": [{"type": "text", "text": text}]});
                match params["name"].as_str().unwrap() {
                    "echo" => text(params["arguments"].to_string()),
                    "env" => {
                        let vars = std::env::vars_os().map(|(name, value)| {
                            let name = name.to_string_lossy().into_owned();
                            (name, Value::from(value.to_string_lossy()))
                        });
                        text(Value::Object(vars.collect()).to_string())
                    }
                    "fail" => {
                        json!({"content": [{"type": "text", "text": "it failed"}], "isError": true})
                    }
                    "added" => text("added".into()),
                    // A tool `LH_TEST_MCP_LIST` made: answer with its name.
                    listed if listed.starts_with('t') && listed.contains('_') => {
                        text(listed.into())
                    }
                    "structured" => json!({"content": [], "structuredContent": {"n": 1}}),
                    "parts" => json!({"content": [
                        {"type": "text", "text": "see"},
                        {"type": "image", "data": "AAAA", "mimeType": "image/png"},
                        {"type": "resource_link", "uri": "file:///x", "name": "x"},
                    ]}),
                    "crash" => {
                        // Not `eprintln!`, which the test harness captures.
                        std::io::stderr()
                            .write_all(b"crashing on purpose\n")
                            .unwrap();
                        process::exit(3);
                    }
                    "slow" => {
                        move_clock(3_600_000);
                        continue;
                    }
                    "huge" => {
                        let body = "x".repeat(17 * 1024 * 1024);
                        send(json!({"jsonrpc": "2.0", "id": id,
                            "result": {"content": [{"type": "text", "text": body}]}}));
                        continue;
                    }
                    // An answer to a request lh gave up on, then this one's.
                    "stale" => {
                        let body = "x".repeat(17 * 1024 * 1024);
                        send(json!({"jsonrpc": "2.0", "id": "older",
                            "result": {"content": [{"type": "text", "text": body}]}}));
                        // With `LH_TEST_MCP_STALE_MS`, only the old answer
                        // comes, after the clock moves: a deadline, not a reply.
                        if let Ok(by) = std::env::var("LH_TEST_MCP_STALE_MS") {
                            move_clock(by.parse().unwrap());
                            continue;
                        }
                        let fresh = text("fresh".into());
                        send(json!({"jsonrpc": "2.0", "id": id, "result": fresh}));
                        continue;
                    }
                    "burst" => {
                        send(json!({"jsonrpc": "2.0", "id": id, "result": text("burst".into())}));
                        for _ in 0..128 {
                            send(json!({"jsonrpc": "2.0", "method": "notifications/progress"}));
                        }
                        process::exit(0);
                    }
                    "batch" => {
                        let note = json!({"jsonrpc": "2.0", "method": "notifications/progress"});
                        send(json!([note]));
                        send(json!([
                            {"jsonrpc": "2.0", "id": "b1", "method": "ping"},
                            note,
                            {"jsonrpc": "2.0", "id": "b2", "method": "roots/list"},
                        ]));
                        let line = lines.next().unwrap().unwrap();
                        writeln!(log, "{line}").unwrap();
                        let result = json!({"jsonrpc": "2.0", "id": id, "result": text(line)});
                        send(json!([result, {"jsonrpc": "2.0", "id": "b3", "method": "ping"}]));
                        continue;
                    }
                    "stubborn" => {
                        ignore_term();
                        stubborn = true;
                        text("stubborn".into())
                    }
                    // Ignores TERM and its stdin closing, and never answers:
                    // only a kill ends it.
                    "deaf" => {
                        ignore_term();
                        stubborn = true;
                        move_clock(3_600_000);
                        continue;
                    }
                    "flood" => {
                        for n in 0..10_000 {
                            send(
                                json!({"jsonrpc": "2.0", "id": format!("f{n}"), "method": "ping"}),
                            );
                            send(json!({"jsonrpc": "2.0", "method": "notifications/progress"}));
                        }
                        text("flooded".into())
                    }
                    "ping" => {
                        send(json!({"jsonrpc": "2.0", "id": "s1", "method": "ping"}));
                        send(json!({"jsonrpc": "2.0", "id": "s2", "method": "roots/list"}));
                        let mut answers = Vec::new();
                        for _ in 0..2 {
                            let line = lines.next().unwrap().unwrap();
                            writeln!(log, "{line}").unwrap();
                            answers.push(line);
                        }
                        text(answers.join("\n"))
                    }
                    other => panic!("no tool {other}"),
                }
            }
            // Notifications need no answer.
            _ => continue,
        };
        // A notice that changes the list is sent before the answer, so a
        // reader sees it while the list is read, not after: one sent later
        // may still be in flight when the catalog is kept.
        if method == "tools/list" && std::env::var_os("LH_TEST_MCP_LIST_CHANGED").is_some() {
            send(json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}));
        }
        send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
        if method == "initialize" && std::env::var_os("LH_TEST_MCP_CLOSE_STDIN").is_some() {
            // The answer is out; close our read end and keep the output open.
            // SAFETY: this child owns fd 0 and never reads stdin again.
            drop(unsafe { fs::File::from_raw_fd(0) });
            loop {
                thread::park();
            }
        }
    }
    // A stubborn one outlives its stdin, its output open, until killed.
    if stubborn {
        loop {
            thread::park();
        }
    }
    process::exit(0);
}

/// SHA-256 of `bytes`, written from FIPS 180-4 here so a portable crate's
/// tests check digests against a second implementation, never the host's.
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut message = bytes.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&(bytes.len() as u64 * 8).to_be_bytes());
    for block in message.chunks(64) {
        let mut w = [0u32; 64];
        for (i, word) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = (w[i - 16].wrapping_add(s0))
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = (hh.wrapping_add(s1))
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            (hh, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(t1), c, b, a, t1.wrapping_add(t2));
        }
        for (state, add) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *state = state.wrapping_add(add);
        }
    }
    let mut out = [0u8; 32];
    for (chunk, word) in out.chunks_mut(4).zip(h) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// The live same-user process serving an owned socket, for test cleanup and
/// measurement. Never trusts PID files, symlinks or stale socket names. A full
/// backlog cannot block cleanup; the nonblocking connect has a one-second cap.
pub fn runtime_pid(path: &Path) -> Option<libc::pid_t> {
    use std::os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, MetadataExt},
    };
    // SAFETY: geteuid has no arguments or memory effects.
    let uid = unsafe { libc::geteuid() };
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_socket() || meta.uid() != uid {
        return None;
    }
    let stream = runtime_connection(path).ok()?;
    let fd = stream.as_raw_fd();
    #[cfg(target_os = "linux")]
    let (peer_uid, pid) = {
        // SAFETY: ucred is a plain C integer struct with a valid zero value.
        let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
        let mut length = std::mem::size_of_val(&credentials) as libc::socklen_t;
        // SAFETY: connected socket and correctly sized writable credential storage.
        if unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut credentials as *mut libc::ucred).cast(),
                &mut length,
            )
        } != 0
            || length as usize != std::mem::size_of_val(&credentials)
        {
            return None;
        }
        (credentials.uid, credentials.pid)
    };
    #[cfg(target_os = "macos")]
    let (peer_uid, pid) = {
        let (mut peer_uid, mut gid) = (0, 0);
        // SAFETY: connected socket and writable uid/gid values.
        if unsafe { libc::getpeereid(fd, &mut peer_uid, &mut gid) } != 0 {
            return None;
        }
        let mut pid: libc::pid_t = 0;
        let mut length = std::mem::size_of_val(&pid) as libc::socklen_t;
        // SAFETY: connected socket and correctly sized writable PID storage.
        if unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut length,
            )
        } != 0
            || length as usize != std::mem::size_of_val(&pid)
        {
            return None;
        }
        (peer_uid, pid)
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        (peer_uid == uid && pid > 1).then_some(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = fd;
        None
    }
}

fn runtime_connection(path: &Path) -> std::io::Result<std::os::unix::net::UnixStream> {
    use std::{
        io,
        os::{fd::FromRawFd, unix::ffi::OsStrExt},
    };
    // SAFETY: socket returns a fresh descriptor and takes no pointers.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: socket succeeded; this is its sole owning Rust wrapper.
    let stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
    // SAFETY: fcntl changes only this valid socket's descriptor flags.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    stream.set_nonblocking(true)?;
    // SAFETY: sockaddr_un is a plain C address struct, initialized below.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    for (to, from) in address.sun_path.iter_mut().zip(bytes) {
        *to = *from as libc::c_char;
    }
    let length =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    #[cfg(target_os = "macos")]
    {
        address.sun_len = length as u8;
    }
    // SAFETY: initialized AF_UNIX address with its exact in-bounds length.
    let status =
        unsafe { libc::connect(fd, (&address as *const libc::sockaddr_un).cast(), length) };
    if status == 0 {
        return Ok(stream);
    }
    let error = io::Error::last_os_error();
    // Linux EAGAIN on a full backlog did not start a connection.
    if error.raw_os_error() != Some(libc::EINPROGRESS) {
        return Err(error);
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        let millis = remaining.as_millis().clamp(1, 1000) as libc::c_int;
        // SAFETY: initialized writable pollfd with a bounded wait.
        let status = unsafe { libc::poll(&mut poll, 1, millis) };
        if status < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if status == 0 {
            continue;
        }
        if let Some(error) = stream.take_error()? {
            return Err(error);
        }
        return Ok(stream);
    }
}
