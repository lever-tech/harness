#![allow(dead_code)]
use serde_json::Value;
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    process::{Command, Output, Stdio},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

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
        "api_key_env",
        "credential",
        "auth_dir",
        "max_tokens",
        "reasoning_effort",
        "reasoning_efforts",
        "cost",
        "context_tokens",
        "extra_body",
    ] {
        if let Some(field) = map.remove(key) {
            profile.insert(key.into(), field);
        }
    }
    map.insert("profiles".into(), serde_json::json!({"fixture": profile}));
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
