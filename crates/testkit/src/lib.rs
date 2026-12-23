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
    io::{Error, ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::DirBuilderExt,
    },
    path::{Path, PathBuf},
    process::{self, Command, Output, Stdio},
    sync::{
        Arc, Mutex, PoisonError,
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

/// A listener on a loopback port, and what keeps that port from everyone else
/// once the listener closes. A peer that sent its last reply stops listening,
/// and a client that asks once more is to be refused: were the port free by
/// then, another test's peer could be on it, answer that client, and leave its
/// own with no reply.
///
/// On Linux a second socket is bound to the port first and never listens.
/// Elsewhere two sockets cannot share the address, and the port is only the
/// listener's.
pub fn own_port() -> (TcpListener, Option<OwnedFd>) {
    #[cfg(target_os = "linux")]
    {
        let held = bound(true);
        let port = port_of(&held);

        (TcpListener::bind(("127.0.0.1", port)).unwrap(), Some(held))
    }

    #[cfg(not(target_os = "linux"))]
    (TcpListener::bind(("127.0.0.1", 0)).unwrap(), None)
}

/// A server that answers each request with the next reply. Dropped, it stops
/// waiting for requests that will not come.
pub struct Peer {
    pub url: String,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Vec<Captured>>>,
    /// The port, kept from every other test until this peer goes.
    _held: Option<OwnedFd>,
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
        Self::serve_seen(count, move |n, _, stream| answer(n, stream))
    }
    /// Takes up to `count` connections, and has `answer` reply to each
    /// connection's request, given its number and what it carried.
    pub fn serve_seen(
        count: usize,
        mut answer: impl FnMut(usize, &Captured, &mut TcpStream) + Send + 'static,
    ) -> Self {
        let (listener, held) = own_port();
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
                let request = read_request(&mut stream);
                answer(n, &request, &mut stream);
                captured.push(request);
            }
            captured
        });
        Self {
            url,
            stop,
            thread: Some(thread),
            _held: held,
        }
    }
    /// Takes connections until [`Self::stop`], replying to each with what
    /// it carried. For a client whose number of requests is not fixed.
    pub fn serve_open(
        mut answer: impl FnMut(usize, &Captured, &mut TcpStream) + Send + 'static,
    ) -> Self {
        let (listener, held) = own_port();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            let mut captured = Vec::new();
            for n in 0.. {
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
                let request = read_request(&mut stream);
                answer(n, &request, &mut stream);
                captured.push(request);
            }
            captured
        });
        Self {
            url,
            stop,
            thread: Some(thread),
            _held: held,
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
/// A loopback address that refuses every connection, and that nobody else can
/// answer on: the port is held by a socket that never listens. A listener
/// dropped and left free is not that: the next socket to bind may take the
/// port and answer, which is what a test asking for a failure to connect must
/// never race.
pub struct Refused {
    /// What holds the port: given up with the address.
    _held: OwnedFd,
    url: String,
}
impl Refused {
    /// Binds a port on the loopback address, and never listens on it. What
    /// connects is refused, as it is by a port nothing was bound to.
    pub fn open() -> Self {
        let held = bound(false);
        let url = format!("http://127.0.0.1:{}", port_of(&held));

        Self { _held: held, url }
    }
    /// The address to send a request to, which never leaves.
    pub fn url(&self) -> &str {
        &self.url
    }
}
/// A socket bound to a loopback port of the kernel's choosing, which never
/// listens. `shared` lets one listener bind the same port after it.
fn bound(shared: bool) -> OwnedFd {
    // SAFETY: a stream socket of this process's own, taken into a descriptor
    // that closes it; setsockopt and bind only read what they are given.
    unsafe {
        let socket = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
        assert!(socket >= 0, "{}", Error::last_os_error());
        let held = OwnedFd::from_raw_fd(socket);
        libc::fcntl(socket, libc::F_SETFD, libc::FD_CLOEXEC);

        let on = libc::c_int::from(shared);
        let size = size_of::<libc::c_int>() as libc::socklen_t;
        let option = (&raw const on).cast();
        let set = libc::setsockopt(socket, libc::SOL_SOCKET, libc::SO_REUSEADDR, option, size);
        assert_eq!(set, 0, "{}", Error::last_os_error());

        let mut address: libc::sockaddr_in = std::mem::zeroed();
        address.sin_family = libc::AF_INET as _;
        address.sin_addr.s_addr = libc::INADDR_LOOPBACK.to_be();
        let length = size_of::<libc::sockaddr_in>() as libc::socklen_t;
        let bound = libc::bind(socket, (&raw const address).cast(), length);
        assert_eq!(bound, 0, "{}", Error::last_os_error());

        held
    }
}
/// The port `socket` is bound to.
fn port_of(socket: &OwnedFd) -> u16 {
    // SAFETY: getsockname writes only the address and length it is given.
    unsafe {
        let mut address: libc::sockaddr_in = std::mem::zeroed();
        let mut length = size_of::<libc::sockaddr_in>() as libc::socklen_t;
        let pointed = (&raw mut address).cast();
        let named = libc::getsockname(socket.as_raw_fd(), pointed, &mut length);
        assert_eq!(named, 0, "{}", Error::last_os_error());

        u16::from_be(address.sin_port)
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
/// The clock moves, one at a time in this process. A test moves one
/// directory's clock from more than one thread -- a stalled peer's tick and a
/// wait the client reported -- and a move reads the time, writes the next
/// beside it under one name, and renames it over: two at once read the same
/// time, and lose one of the moves or rename a name the other took.
static MOVING: Mutex<()> = Mutex::new(());
/// Moves the test clock of every `lh` run in `dir` forward by `by`. The new
/// time goes in whole: written beside, then renamed over.
pub fn advance(dir: &Path, by: Duration) {
    let _moving = MOVING.lock().unwrap_or_else(PoisonError::into_inner);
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
    tool_call(index, id, "shell", json!({ "command": command }))
}
/// One chat completions call of `tool` with `arguments`.
pub fn tool_call(index: usize, id: &str, tool: &str, arguments: Value) -> Value {
    let arguments = arguments.to_string();
    json!({"index":index,"id":id,"type":"function","function":{"name":tool,"arguments":arguments}})
}
/// A whole one-pixel PNG, eight-bit RGB: its chunk checksums right, its
/// image data one zlib stream of that one row, and a chunk a reader skips
/// besides, as a file a camera wrote may hold.
pub fn png() -> Vec<u8> {
    let chunk = |kind: &[u8], data: &[u8]| {
        let length = (data.len() as u32).to_be_bytes();
        let mut bytes = [&length[..], kind, data].concat();

        bytes.extend(crc32(&bytes[4..]).to_be_bytes());
        bytes
    };
    let header = [
        &1u32.to_be_bytes()[..],
        &1u32.to_be_bytes(),
        &[8, 2, 0, 0, 0],
    ]
    .concat();
    // One scanline: its filter byte, and the three bytes of the one pixel.
    let row: [u8; 4] = [0, 0, 0, 0];
    let image = [
        &[0x78, 0x01, 0x01, 0x04, 0x00, 0xfb, 0xff][..],
        &row,
        &adler(&row).to_be_bytes(),
    ]
    .concat();

    [
        &b"\x89PNG\r\n\x1a\n"[..],
        &chunk(b"IHDR", &header),
        &chunk(b"tEXt", b"a\0b"),
        &chunk(b"IDAT", &image),
        &chunk(b"IEND", b""),
    ]
    .concat()
}

/// CRC-32, as a PNG chunk carries it over its type and data.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = match crc & 1 {
                1 => 0xedb8_8320 ^ (crc >> 1),
                _ => crc >> 1,
            };
        }
    }
    !crc
}

/// zlib's check of the bytes a stream holds.
fn adler(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in bytes {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    b << 16 | a
}

/// The items of a captured request, whatever its wire.
pub fn items(captured: &Captured) -> Vec<Value> {
    let body = body(captured);
    let items = body["messages"].as_array().or(body["input"].as_array());
    let mut flat = Vec::new();
    for item in items.unwrap() {
        match (&body["system"], item["content"].as_array()) {
            (Value::Array(_), Some(blocks)) => flat.extend(blocks.iter().cloned()),
            _ => flat.push(item.clone()),
        }
    }
    flat
}
/// The text a captured request gives as the result of call `id`: string
/// content only, as the chat and responses wires send it.
pub fn tool_result(captured: &Captured, id: &str) -> String {
    let items = items(captured);
    let found = items.iter().find(|item| {
        item["tool_call_id"] == id
            || (item["type"] == "function_call_output" && item["call_id"] == id)
            || (item["type"] == "tool_result" && item["tool_use_id"] == id)
    });
    let found = found.unwrap_or_else(|| panic!("no result for {id}"));
    let text = found.get("content").or(found.get("output")).unwrap();
    text.as_str().unwrap().to_owned()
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
include!("config.rs");

/// The name of the one shell a profile that names none has, as the
/// configuration writes it: this crate reaches no lh crate, so it is not
/// `lh_core::argv::SHELL_NAME`.
const SHELL: &str = "shell";

/// A fixture's shell, as the configuration writes one: its commands run
/// through `words`, a JSON array of the program and its arguments, and what
/// else the test adds to the record, such as a `timeout_s`.
pub fn shell(words: &Value) -> Value {
    json!({"command": words})
}

/// A fixture's shell whose commands run in the directory lh runs in,
/// through the POSIX shell, so a machine without bash runs them too.
pub fn sh() -> Value {
    json!({
        "command": ["env", "-C", "$target", "/bin/sh", "-c"],
        "cwd": "$target",
        "target": "$PWD",
    })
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
/// What `command` printed, both pipes read as they come: a program a test runs
/// to its end, started as [`spawn`] starts one.
pub fn output(command: &mut Command) -> Output {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());

    collect(spawn(command).unwrap())
}
/// `output` of a `child` spawned with piped stdout and stderr.
pub fn collect(mut child: Child) -> Output {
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

include!("process.rs");
