/// The one way a test starts a program: `command` spawned so that the process
/// ends with the test however the test ends, handed back as the [`Child`] the
/// test owns.
///
/// The cleanup a test writes runs for a test that returns and for one that
/// panics, and for nothing else: a run given `SIGKILL`, an abort, an
/// interrupt reaches no line of test code at all. So the kernel is told
/// before the program runs — `PR_SET_PDEATHSIG` with `SIGKILL` — and the
/// process spawned here ends with the test that spawned it, however that test
/// ends. The signal follows the thread that forked, which for a test is the
/// thread libtest runs it on; a test that starts a program from a thread of
/// its own keeps that thread for as long as the program is its.
///
/// What that process starts is not covered: the signal is cleared by `fork`,
/// so it is one bound deep. A process lh detaches for itself — the owner a
/// client starts when no daemon is there, which `setsid`s to outlive the
/// client, and the command of a turn — outlives the test on its own terms. So
/// a test that needs an owner starts one here; the owner a test lets its own
/// client start leaves when the test's temporary root goes, which it watches,
/// and one a killed test leaves behind waits out its rest.
///
/// `--test-threads=1` runs a test on the thread that started the run, so a
/// panic there ends the test and not the thread: [`Child`]'s own end covers
/// that, as it covers every path where a test lets the handle go before the
/// program is done. macOS has no such signal, and there the guard alone ends
/// a child a test dropped: a helper that must end itself when it is told its
/// parent is gone uses [`die_with_parent`].
///
/// Every start holds [`FORKING`] until the program runs, so [`close`] can
/// shut a descriptor that no start in flight has a copy of.
pub fn spawn(command: &mut Command) -> std::io::Result<Child> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        let parent = process::id() as libc::pid_t;
        let hook = move || {
            // SAFETY: between the fork and the exec this calls two things that
            // take numbers, read no memory of their own and take no lock.
            unsafe {
                if prctl(PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // The process that forked may have gone before the kernel was
                // told, which leaves this child in a stranger's keeping.
                if libc::getppid() != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
            }
            Ok(())
        };
        // SAFETY: the hook does only what may run between fork and exec.
        unsafe { command.pre_exec(hook) };
    }

    let _forking = FORKING
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    command.spawn().map(|child| Child(Some(child)))
}

/// The starts in flight. A `pre_exec` hook makes a start fork this process,
/// and between the fork and the exec the child holds a copy of every
/// descriptor here, even a close-on-exec one.
static FORKING: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// Closes `end`, the only end this process holds of a pipe, while no start is
/// in flight: whoever is at the other end finds it gone at the next write,
/// where a plain drop leaves it open for as long as another test's fork takes
/// to run its program.
pub fn close<T>(end: T) {
    let _forking = FORKING
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    drop(end);
}
/// The parent-death signal, as `linux/prctl.h` numbers it.
#[cfg(target_os = "linux")]
const PR_SET_PDEATHSIG: std::ffi::c_int = 1;
#[cfg(target_os = "linux")]
unsafe extern "C" {
    /// The C library's own `prctl`, which the `libc` crate leaves out here:
    /// the operation this crate asks for takes plain numbers.
    fn prctl(option: std::ffi::c_int, ...) -> std::ffi::c_int;
}

/// The process a test started: [`spawn`]'s handle, ended with the test. The
/// kernel ends it when the thread that forked it goes; this one ends it when
/// the test lets the handle go, which is the path a test takes where libtest
/// runs it on the thread that started the run. A child the test already ended
/// is reaped here, so a test leaves no process in the table.
pub struct Child(Option<process::Child>);
impl Child {
    /// The process waited for, as the program's whole output.
    pub fn wait_with_output(mut self) -> std::io::Result<Output> {
        self.0.take().unwrap().wait_with_output()
    }
}
impl std::ops::Deref for Child {
    type Target = process::Child;
    fn deref(&self) -> &process::Child {
        self.0.as_ref().unwrap()
    }
}
impl std::ops::DerefMut for Child {
    fn deref_mut(&mut self) -> &mut process::Child {
        self.0.as_mut().unwrap()
    }
}
impl Drop for Child {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        // A child that already left answers both with an error, and the wait
        // reaps the one that did not.
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// The command of a fake MCP server: this test binary again, running only
/// the test `test`, which calls [`mcp_server`]. It logs each line it reads
/// to `log`, moves the test clock in `clock`, answers `initialize` with
/// `version`, and is told the PID of the process that starts it — the one that
/// named itself in `LH_TEST_PARENT_PID`, else the shell's own parent, whether
/// that is the test, `lh` or a shell of the test's — so it can end with that
/// process even if that process goes before the server looks.
pub fn mcp_command(test: &str, log: &Path, clock: &Path, version: &str) -> Vec<String> {
    let script = r#"LH_TEST_MCP="$1" LH_CLOCK="$2" LH_TEST_MCP_VERSION="$3" LH_TEST_PARENT_PID="${LH_TEST_PARENT_PID:-$PPID}" exec "$0" --exact "$4" -q --test-threads=1 3>&1 >/dev/null"#;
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
/// How long a fake server's parent may be gone before its child notices: the
/// bound on a helper's life that no cleanup in the test can promise.
const PARENT_CHECK: Duration = Duration::from_millis(50);

/// Ends this process once the one that started it is gone, however that parent
/// went: a `Drop` in the test covers a test that returns, and nothing covers a
/// run that is killed, aborts or is interrupted. The fixtures that must ignore
/// TERM and their stdin closing would otherwise park until the machine noticed.
/// Nothing portable names a parent's death: `PR_SET_PDEATHSIG` follows the
/// parent thread, so a child spawned by a thread that ends early would be
/// killed while its test still runs, and macOS has no such signal at all. This
/// asks the kernel who its parent is every `PARENT_CHECK` instead; a live
/// process keeps its ID, so any other answer is a parent already gone. The one
/// that starts a helper names itself in `LH_TEST_PARENT_PID`: a parent killed
/// between the fork and this first answer would otherwise leave a baseline
/// taken from the process that reaped the child, and none of it would notice.
pub fn die_with_parent() {
    let named = std::env::var("LH_TEST_PARENT_PID").ok().map(|pid| {
        pid.trim()
            .parse::<libc::pid_t>()
            .unwrap_or_else(|_| panic!("LH_TEST_PARENT_PID={pid}"))
    });
    let parent = named.unwrap_or_else(|| {
        // SAFETY: getppid takes no arguments and reads no memory.
        unsafe { libc::getppid() }
    });
    let watch = move || {
        loop {
            // SAFETY: getppid takes no arguments and reads no memory.
            if unsafe { libc::getppid() } != parent {
                process::exit(0);
            }
            thread::sleep(PARENT_CHECK);
        }
    };
    thread::Builder::new()
        .name("parent".into())
        .spawn(watch)
        .unwrap();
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
/// `deaf` makes it ignore both too and never answer; either ends with the
/// test that started it. With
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
    // A test may end in a way no cleanup of its own sees: this server ends
    // with it regardless.
    die_with_parent();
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
    // A stubborn one outlives its stdin and its output stays open, until it is
    // killed or the test that started it ends.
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
