#![allow(dead_code)]
use serde_json::{Value, json};
use std::{
    fs,
    io::{ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{self, Command, Output, Stdio},
    sync::atomic::{AtomicU32, Ordering},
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
        let name = format!("harness-test-{}-{count}", process::id());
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
pub struct Peer {
    pub url: String,
    thread: Option<JoinHandle<Vec<Captured>>>,
}
impl Peer {
    pub fn start(replies: Vec<Vec<u8>>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let thread = thread::spawn(move || {
            let mut captured = Vec::new();
            for reply in replies {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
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
                let _ = stream.write_all(&reply);
            }
            captured
        });
        Self {
            url,
            thread: Some(thread),
        }
    }
    pub fn finish(mut self) -> Vec<Captured> {
        self.thread.take().unwrap().join().unwrap()
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
pub fn read_request(stream: &mut TcpStream) -> Captured {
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
/// The harness binary run in `dir`, with `HOME` and the XDG directories in it.
/// `HARNESS_BIN` names another build to test, such as a port.
// Unit tests share this module but have no binary.
#[allow(clippy::option_env_unwrap)]
pub fn harness(dir: &Path) -> Command {
    let binary = match std::env::var_os("HARNESS_BIN") {
        Some(binary) => binary,
        None => option_env!("CARGO_BIN_EXE_harness")
            .expect("an integration test")
            .into(),
    };
    let mut command = Command::new(binary);
    command
        .current_dir(dir)
        .env_remove("HARNESS_BIN")
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_STATE_HOME", dir.join("state"));
    command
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
        "compact_soft_tokens",
        "compact_hard_tokens",
        "extra_body",
    ] {
        if let Some(field) = map.remove(key) {
            profile.insert(key.into(), field);
        }
    }
    map.insert("profiles".into(), json!({"fixture": profile}));
    Value::Object(map)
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
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!("child timeout: {:?}", output);
        }
        thread::sleep(Duration::from_millis(5));
    }
}
