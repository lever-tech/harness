mod support;
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use support::{Peer, events, response};

struct Pty {
    master: File,
    slave: File,
    child: Child,
    before: libc::termios,
    output: String,
}
impl Pty {
    fn start(root: &Path, args: &[&str]) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 24,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: writable descriptor storage and a valid winsize. openpty returns
        // two new owned descriptors; no name buffer or termios input is supplied.
        assert_eq!(
            // SAFETY: descriptor outputs and optional winsize are valid; see above.
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    // `winsize` is mutable on some platforms and const on others;
                    // a raw pointer coerces to either without tripping lints.
                    &raw mut size,
                )
            },
            0
        );
        // SAFETY: successful openpty transferred ownership of these descriptors.
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        // SAFETY: valid owned descriptors, no pointer arguments. Do not inherit
        // the parent's master or spare slave across exec.
        unsafe {
            assert_eq!(
                libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC),
                0
            );
            assert_eq!(
                libc::fcntl(slave.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC),
                0
            );
            assert_eq!(
                libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK),
                0
            );
        }
        let before = termios(&master);
        let mut command = Command::new(env!("CARGO_BIN_EXE_harness"));
        command
            .args(args)
            .current_dir(root)
            .env("HOME", root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("TERM", "xterm-256color")
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
        // Give the child its own session and make the pty its controlling
        // terminal. Otherwise crossterm resolves `/dev/tty` to the test
        // runner's terminal and reads that size instead of the pty's, so
        // `resize` never reaches the TUI.
        let slave_fd = slave.as_raw_fd();
        // SAFETY: setsid and TIOCSCTTY are async-signal-safe and allocate
        // nothing; `slave_fd` stays open across the fork until exec.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        Self {
            master,
            slave,
            child,
            before,
            output: String::new(),
        }
    }
    fn send(&mut self, input: &[u8]) {
        self.master.write_all(input).unwrap();
    }
    fn resize(&mut self, columns: u16, rows: u16) {
        let size = libc::winsize {
            ws_row: rows,
            ws_col: columns,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: valid tty descriptor, winsize storage, and this exact owned child PID.
        unsafe {
            assert_eq!(
                libc::ioctl(self.slave.as_raw_fd(), libc::TIOCSWINSZ, &size),
                0
            );
            assert_eq!(libc::kill(self.child.id() as i32, libc::SIGWINCH), 0);
        }
        // Let the resize reach the event loop before sending input; see next_frame.
        self.next_frame();
    }
    fn read(&mut self) {
        let mut bytes = [0; 65536];
        loop {
            match self.master.read(&mut bytes) {
                Ok(0) => break,
                Ok(n) => self.output.push_str(&String::from_utf8_lossy(&bytes[..n])),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("PTY read: {error}"),
            }
        }
    }
    fn until(&mut self, text: &str) {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            self.read();
            if self.frame().contains(text)
                && (!self.output.contains("\x1b[?25l") || self.output.contains("\x1b[?25h"))
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "missing {text:?}: {:?}",
                self.output
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
    /// Wait for one complete redraw. A SIGWINCH and tty input can otherwise
    /// arrive in the same crossterm poll batch, where the resize path drops the
    /// input readiness (crossterm 0.29 with mio's edge-triggered epoll). Sending
    /// input only after the resize redraw keeps the two events in separate
    /// batches.
    fn next_frame(&mut self) {
        let start = self.output.len();
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            self.read();
            let suffix = &self.output[start..];
            if suffix
                .rsplit("\x1b[?25l")
                .next()
                .is_some_and(|frame| frame.contains("\x1b[?25h"))
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "no redraw: {:?}",
                &self.output[start..]
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
    fn frame(&self) -> &str {
        self.output
            .rsplit("\x1b[?25l")
            .find(|frame| frame.contains("\x1b[?25h"))
            .unwrap_or(&self.output)
    }
    fn finish(&mut self, code: i32) {
        assert_eq!(self.wait_code(), code, "{}", self.output);
        let after = termios(&self.master);
        assert_eq!(after.c_lflag, self.before.c_lflag, "raw mode not restored");
        assert_eq!(after.c_iflag, self.before.c_iflag);
        assert_eq!(after.c_oflag, self.before.c_oflag);
        assert!(
            self.output.contains("\x1b[?1049l"),
            "alternate screen not restored"
        );
        assert!(
            self.output.contains("\x1b[?1006l"),
            "mouse capture not restored"
        );
    }
    /// Wait for exit and return the code. Terminal restoration is not implied:
    /// a failure before the alternate screen was entered never changed it.
    fn wait_code(&mut self) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            self.read();
            if let Some(status) = self.child.try_wait().unwrap() {
                self.read();
                return status.code().unwrap_or(-1);
            }
            assert!(Instant::now() < deadline, "TUI did not exit");
            thread::sleep(Duration::from_millis(10));
        }
    }
}
impl Drop for Pty {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn termios(file: &File) -> libc::termios {
    // SAFETY: tcgetattr initializes valid termios storage using the owned tty fd.
    unsafe {
        let mut result = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(file.as_raw_fd(), &mut result), 0);
        result
    }
}
fn write(path: &Path, value: Value) {
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}
fn configure(root: &Path, endpoint: &str) {
    let dir = root.join("config/harness");
    fs::create_dir_all(&dir).unwrap();
    write(
        &dir.join("config.json"),
        support::config(
            json!({"version":1,"endpoint":endpoint,"model":"fixture","allow_http":true,"cwd":root,"policy":"policy.json",
                   "cost":{"input_usd_per_million":1.0,"output_usd_per_million":2.0}}),
        ),
    );
    write(
        &dir.join("policy.json"),
        json!({"version":1,"fallback":"allow","fragments":[]}),
    );
    write(
        &dir.join("tui.json"),
        json!({"version":1,"models":{"fixture":{"context_tokens":10000}}}),
    );
}
fn chat(command: Option<&str>, text: &str) -> Vec<u8> {
    let delta = match command {
        Some(command) => {
            json!({"content":text,"tool_calls":[{"index":0,"id":"tool-1","type":"function","function":{"name":"shell","arguments":json!({"command":command,"cwd":"."}).to_string()}}]})
        }
        None => json!({"content":text}),
    };
    response(
        &(events(&[
            json!({"choices":[{"index":0,"delta":delta,"finish_reason":if command.is_some(){"tool_calls"}else{"stop"}}]}),
            json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":100,"total_tokens":1100}}),
        ]) + "data: [DONE]\n\n"),
    )
}

fn batch(commands: &[(&str, &str)]) -> Vec<u8> {
    let calls: Vec<_> = commands.iter().enumerate().map(|(index, (id, command))| {
        json!({"index":index,"id":id,"type":"function","function":{"name":"shell","arguments":json!({"command":command,"cwd":".","timeout_ms":2000}).to_string()}})
    }).collect();
    response(
        &(events(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]}),
        ]) + "data: [DONE]\n\n"),
    )
}
fn session_path(root: &Path) -> std::path::PathBuf {
    fs::read_dir(root.join("state/harness/sessions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
}
fn session_cwd(path: &Path) -> String {
    let first = fs::read_to_string(path.join("conversation.jsonl")).unwrap();
    let value: Value = serde_json::from_str(first.lines().next().unwrap()).unwrap();
    value["cwd"].as_str().unwrap().to_owned()
}
fn session_id(path: &Path) -> String {
    path.file_name().unwrap().to_str().unwrap().to_owned()
}
fn log(path: &Path) -> Vec<Value> {
    fs::read_to_string(path.join("conversation.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}
fn inspect(path: &Path) -> std::process::Output {
    support::output(
        Command::new(env!("CARGO_BIN_EXE_harness"))
            .args(["session", "inspect"])
            .arg(path),
    )
}

#[test]
fn approval_is_explicit_once_only_and_deny_continues_without_changing_policy() {
    for click_approve in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let peer = Peer::start(vec![
            batch(&[
                ("one", "mkdir once"),
                ("two", "mkdir once"),
                ("three", "touch never"),
            ]),
            chat(None, "approval completed"),
        ]);
        configure(tmp.path(), &format!("{}/model", peer.url));
        let policy = tmp.path().join("config/harness/policy.json");
        write(
            &policy,
            json!({"version":1,"fallback":"ask","fragments":[]}),
        );
        let original_policy = fs::read(&policy).unwrap();
        let mut tui = Pty::start(tmp.path(), &[]);
        tui.until("Session:");
        tui.send(b"request\r");
        tui.until("[Approve once: Ctrl-Y]");
        assert!(tui.frame().contains("mkdir once"));
        assert!(tui.frame().contains("Working directory:"));
        assert!(tui.frame().contains("Shell:"));
        assert!(tui.frame().contains("Timeout: 2000 ms"));
        // Paste and ordinary typing cannot be mistaken for an approval.
        tui.send(b"\x1b[200~\x19yes\r\x1b[201~a");
        thread::sleep(Duration::from_millis(100));
        assert!(!tmp.path().join("once").exists());
        let path = session_path(tmp.path());
        assert!(!path.join("tool-0.bin").exists());
        assert!(!log(&path).iter().any(|v| v["type"] == "policy"));
        tui.output.clear();
        if click_approve {
            tui.send(b"\x1b[<0;2;23M\x1b[<0;2;23m");
        } else {
            tui.send(b"\x19");
        }
        tui.until("Tool call: \"two\"");
        assert!(tmp.path().join("once").is_dir());
        assert!(path.join("tool-0.bin").is_file());
        assert!(
            !path.join("tool-1.bin").exists(),
            "same command reused an old approval"
        );
        assert_eq!(
            log(&path).iter().filter(|v| v["type"] == "policy").count(),
            1
        );
        // Enter defaults to deny, never approve.
        tui.output.clear();
        tui.send(b"\r");
        tui.until("Tool call: \"three\"");
        tui.output.clear();
        tui.send(b"\x1b[<0;30;23M\x1b[<0;30;23m");
        tui.until("approval completed");
        tui.send(b"\x04");
        tui.finish(0);
        assert!(!tmp.path().join("never").exists());
        assert_eq!(fs::read(&policy).unwrap(), original_policy);
        let records = log(&path);
        let policies: Vec<_> = records.iter().filter(|v| v["type"] == "policy").collect();
        assert_eq!(policies.len(), 3);
        assert_eq!(policies[0]["decision"]["action"], "ask");
        assert_eq!(policies[0]["approval"], "allow_once");
        assert!(policies[0]["not_executed"].is_null());
        for record in &policies[1..] {
            assert_eq!(record["approval"], "deny");
            assert_eq!(record["not_executed"], "denied");
        }
        assert!(inspect(&path).status.success());
        let original = fs::read(path.join("conversation.jsonl")).unwrap();
        let mut reopened = Pty::start(tmp.path(), &["--session", path.to_str().unwrap()]);
        reopened.until("Session:");
        assert!(
            !reopened.frame().contains("[Approve once"),
            "history is not a live permission request"
        );
        reopened.send(b"\x04");
        reopened.finish(0);
        assert_eq!(fs::read(path.join("conversation.jsonl")).unwrap(), original);
        let requests = peer.finish();
        assert_eq!(requests.len(), 2);
        assert!(String::from_utf8_lossy(&requests[1].body).contains("denied"));
        // Even an edited historical approval cannot override a recorded deny.
        let mut tampered = records;
        tampered.iter_mut().find(|v| v["type"] == "policy").unwrap()["decision"]["action"] =
            "deny".into();
        let text = tampered
            .iter()
            .map(|v| format!("{v}\n"))
            .collect::<String>();
        fs::write(path.join("conversation.jsonl"), text).unwrap();
        let rejected = inspect(&path);
        assert!(!rejected.status.success());
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("InvalidApproval"));
    }
}

#[test]
fn cancel_or_exit_while_awaiting_approval_never_executes_and_closes_batch() {
    for action in ["cancel", "exit", "signal"] {
        let tmp = tempfile::tempdir().unwrap();
        let peer = Peer::start(vec![batch(&[
            ("one", "touch never"),
            ("two", "touch later"),
        ])]);
        configure(tmp.path(), &format!("{}/model", peer.url));
        write(
            &tmp.path().join("config/harness/policy.json"),
            json!({"version":1,"fallback":"ask","fragments":[]}),
        );
        let mut tui = Pty::start(tmp.path(), &[]);
        tui.until("Session:");
        tui.send(b"request\r");
        tui.until("[Approve once: Ctrl-Y]");
        let path = session_path(tmp.path());
        match action {
            "cancel" => {
                tui.send(b"\x03");
                tui.until("Turn failed: Canceled");
                tui.send(b"\x04");
                tui.finish(0);
            }
            "exit" => {
                tui.send(b"\x04");
                tui.finish(0);
            }
            _ => {
                // SAFETY: the test owns this exact unreaped child PID.
                let result = unsafe { libc::kill(tui.child.id() as i32, libc::SIGTERM) };
                assert_eq!(result, 0);
                tui.finish(130);
            }
        }
        assert!(!tmp.path().join("never").exists());
        assert!(!tmp.path().join("later").exists());
        assert!(!path.join("tool-0.bin").exists());
        let records = log(&path);
        let policies: Vec<_> = records.iter().filter(|v| v["type"] == "policy").collect();
        assert_eq!(policies.len(), 2);
        assert_eq!(policies[0]["approval"], "cancelled");
        assert!(policies.iter().all(|v| v["not_executed"] == "not_executed"));
        assert_eq!(records.last().unwrap()["outcome"], "failed");
        let report = inspect(&path);
        assert!(report.status.success());
        assert!(String::from_utf8_lossy(&report.stdout).contains("\"history_complete\":true"));
        assert_eq!(peer.finish().len(), 1);
    }
}

#[test]
fn policy_deny_never_offers_an_override() {
    let tmp = tempfile::tempdir().unwrap();
    let peer = Peer::start(vec![
        chat(Some("touch never"), "Checking."),
        chat(None, "denied as requested"),
    ]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    write(
        &tmp.path().join("config/harness/policy.json"),
        json!({"version":1,"fallback":"deny","fragments":[]}),
    );
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until("Session:");
    tui.output.clear();
    tui.send(b"request\r");
    tui.until("denied as requested");
    assert!(!tui.output.contains("[Approve once"));
    assert!(!tmp.path().join("never").exists());
    tui.send(b"\x04");
    tui.finish(0);
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    assert!(String::from_utf8_lossy(&requests[1].body).contains("denied"));
}

#[test]
fn long_commands_must_be_reviewed_and_narrow_terminals_cannot_approve() {
    let tmp = tempfile::tempdir().unwrap();
    let command = format!("echo {}", "x".repeat(7000));
    let peer = Peer::start(vec![
        batch(&[("long", &command)]),
        chat(None, "review completed"),
    ]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    write(
        &tmp.path().join("config/harness/policy.json"),
        json!({"version":1,"fallback":"ask","fragments":[]}),
    );
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until("Session:");
    tui.resize(40, 8);
    tui.send(b"request\r");
    tui.until("Resize to at least");
    let path = session_path(tmp.path());
    tui.send(b"\x19");
    thread::sleep(Duration::from_millis(100));
    assert!(!path.join("tool-0.bin").exists());
    tui.output.clear();
    tui.resize(120, 24);
    tui.until("Review ");
    tui.send(b"\x19");
    thread::sleep(Duration::from_millis(100));
    assert!(!path.join("tool-0.bin").exists());
    for _ in 0..16 {
        if tui.frame().contains("[Approve once: Ctrl-Y]") {
            break;
        }
        tui.send(b"\x1b[6~");
        thread::sleep(Duration::from_millis(50));
        tui.read();
    }
    tui.until("[Approve once: Ctrl-Y]");
    tui.output.clear();
    tui.send(b"\x19");
    tui.until("review completed");
    tui.send(b"\x04");
    tui.finish(0);
    assert!(path.join("tool-0.bin").is_file());
    assert_eq!(
        log(&path).iter().find(|v| v["type"] == "policy").unwrap()["command"],
        command
    );
    assert_eq!(peer.finish().len(), 2);
}

#[test]
fn default_tui_streams_clicks_resizes_continues_and_restores_terminal() {
    let tmp = tempfile::tempdir().unwrap();
    let peer = Peer::start(vec![
        chat(Some("pwd"), "Checking."),
        chat(None, "**plain reply**"),
        chat(None, "second reply"),
    ]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until("Session:");
    tui.output.clear();
    // Bracketed paste must not submit the embedded newline.
    tui.send(b"\x1b[200~hello\nworld\x1b[201~");
    tui.until("world");
    assert!(
        !tmp.path()
            .join("state/harness/sessions")
            .read_dir()
            .unwrap()
            .any(|_| true)
    );
    tui.send(b"\r");
    tui.until("cost est: $0.0024");
    assert!(tui.frame().contains("**plain reply**"));
    assert!(tui.frame().contains("\x1b[48;5;236m"));
    assert!(tui.frame().contains("> hello"));
    assert!(tui.frame().contains("context: 1.1k/10k"));
    assert!(
        !tui.frame().contains(tmp.path().to_str().unwrap()),
        "collapsed result leaked"
    );
    // Two user rows + spacer, assistant row + spacer => command at row 6.
    tui.output.clear();
    tui.send(b"\x1b[<0;2;6M\x1b[<0;2;6m");
    tui.until("cwd: ");
    assert!(
        tui.frame()
            .contains(tmp.path().file_name().unwrap().to_str().unwrap()),
        "{}",
        tui.frame()
    );
    tui.output.clear();
    tui.send(b"\x1b[<0;2;6M\x1b[<0;2;6m");
    tui.until("> $ pwd");
    assert!(!tui.frame().contains("cwd: "));
    // Resize and exercise keyboard expansion as well as the mouse.
    let size = libc::winsize {
        ws_row: 18,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: valid tty descriptor and winsize pointer, exact child PID.
    unsafe {
        assert_eq!(
            libc::ioctl(tui.slave.as_raw_fd(), libc::TIOCSWINSZ, &size),
            0
        );
        libc::kill(tui.child.id() as i32, libc::SIGWINCH);
    }
    tui.next_frame();
    tui.send(b"\x1bsecond\r");
    tui.until("cost est: $0.0036");
    let session = fs::read_dir(tmp.path().join("state/harness/sessions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    tui.send(b"\x04");
    tui.finish(0);
    let captured = peer.finish();
    assert_eq!(captured.len(), 3);
    assert!(String::from_utf8_lossy(&captured[0].body).contains("hello\\nworld"));
    assert!(String::from_utf8_lossy(&captured[2].body).contains("plain reply"));
    let before = fs::read(session.join("conversation.jsonl")).unwrap();
    let mut reopened = Pty::start(tmp.path(), &["--session", session.to_str().unwrap()]);
    reopened.until("cost est: $0.0036");
    assert!(!reopened.frame().contains("cwd: "));
    reopened.send(b"\t\r");
    reopened.until("cwd: ");
    reopened.send(b"\x04");
    reopened.finish(0);
    assert_eq!(
        before,
        fs::read(session.join("conversation.jsonl")).unwrap(),
        "opening history wrote to it"
    );
}

#[test]
fn cancellation_and_sigterm_join_work_and_restore_terminal() {
    for signal in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let peer = Peer::start(vec![chat(Some("sleep 10"), "Waiting.")]);
        configure(tmp.path(), &format!("{}/model", peer.url));
        let mut tui = Pty::start(tmp.path(), &[]);
        tui.until("Session:");
        tui.send(b"wait\r");
        tui.until("$ sleep 10");
        thread::sleep(Duration::from_millis(100));
        tui.output.clear();
        if signal {
            // SAFETY: signal the exact child owned by this test, not a process group.
            assert_eq!(
                // SAFETY: exact child PID owned by this test.
                unsafe { libc::kill(tui.child.id() as i32, libc::SIGTERM) },
                0
            );
            tui.finish(130);
        } else {
            tui.send(b"\x03");
            tui.until("Turn failed: Canceled");
            tui.send(b"\x04");
            tui.finish(0);
        }
        assert_eq!(peer.finish().len(), 1);
    }
}

#[test]
fn ctrl_p_and_slash_profile_switch_models_and_sessions() {
    let tmp = tempfile::tempdir().unwrap();
    let first = Peer::start(vec![chat(None, "first reply"), chat(None, "third reply")]);
    let second = Peer::start(vec![chat(None, "second reply")]);
    let dir = tmp.path().join("config/harness");
    fs::create_dir_all(&dir).unwrap();
    write(
        &dir.join("config.json"),
        json!({
            "default":"first",
            "profiles":{
                "first":{"endpoint":format!("{}/model",first.url),"model":"fixture-first"},
                "second":{"endpoint":format!("{}/model",second.url),"model":"fixture-second"}
            },
            "allow_http":true,
            "cwd":tmp.path(),
            "policy":"policy.json"
        }),
    );
    write(
        &dir.join("policy.json"),
        json!({"version":1,"fallback":"allow","fragments":[]}),
    );
    let sessions = tmp.path().join("state/harness/sessions");
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until("Session:");
    tui.send(b"one\r");
    tui.until("first reply");
    tui.output.clear();
    tui.send(b"\x10");
    tui.until("> Profile");
    tui.send(b"\r");
    tui.until("> first");
    tui.send(b"\x1b[B\r");
    tui.until("Profile second");
    tui.send(b"two\r");
    tui.until("second reply");
    assert_eq!(fs::read_dir(&sessions).unwrap().count(), 2);
    // A routing change starts a new session; the old one stays on disk.
    tui.send(b"/profile first\r");
    tui.until("Profile first");
    tui.send(b"three\r");
    tui.until("third reply");
    tui.send(b"\x04");
    tui.finish(0);
    assert_eq!(fs::read_dir(&sessions).unwrap().count(), 3);
    let first_requests = first.finish();
    let second_requests = second.finish();
    assert_eq!(first_requests.len(), 2);
    assert_eq!(second_requests.len(), 1);
    assert!(String::from_utf8_lossy(&first_requests[0].body).contains("fixture-first"));
    assert!(String::from_utf8_lossy(&second_requests[0].body).contains("fixture-second"));
}

#[test]
fn slash_new_starts_a_fresh_session_in_the_same_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let peer = Peer::start(vec![chat(None, "alpha reply"), chat(None, "beta reply")]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let sessions = tmp.path().join("state/harness/sessions");
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until("Session:");
    tui.send(b"alpha\r");
    tui.until("alpha reply");
    let first = session_path(tmp.path());
    let cwd = session_cwd(&first);
    tui.send(b"/new\r");
    tui.send(b"beta\r");
    tui.until("beta reply");
    assert!(
        !tui.frame().contains("alpha reply"),
        "/new kept the old transcript: {}",
        tui.frame()
    );
    tui.send(b"\x04");
    tui.finish(0);
    assert_eq!(fs::read_dir(&sessions).unwrap().count(), 2);
    let second = fs::read_dir(&sessions)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| *path != first)
        .unwrap();
    assert_eq!(
        session_cwd(&second),
        cwd,
        "/new moved the working directory"
    );
    assert!(
        log(&first)
            .iter()
            .any(|r| r["message"]["content"] == "alpha")
    );
    assert!(
        !log(&first)
            .iter()
            .any(|r| r["message"]["content"] == "beta")
    );
    assert!(
        log(&second)
            .iter()
            .any(|r| r["message"]["content"] == "beta")
    );
    assert!(
        !log(&second)
            .iter()
            .any(|r| r["message"]["content"] == "alpha")
    );
    assert_eq!(peer.finish().len(), 2);
}

#[test]
fn session_picker_and_session_id_resume_in_the_recorded_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let peer = Peer::start(vec![
        chat(None, "alpha reply"),
        chat(None, "beta reply"),
        chat(Some("pwd"), "Checking."),
        chat(None, "delta reply"),
    ]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    // The same provider and model, started in another working directory.
    let other = tmp.path().join("config/harness/project.json");
    write(
        &other,
        support::config(json!({
            "version":1,
            "endpoint":format!("{}/model", peer.url),
            "model":"fixture",
            "allow_http":true,
            "cwd":project,
            "policy":"policy.json"
        })),
    );
    let mut root = Pty::start(tmp.path(), &[]);
    root.until("Session:");
    root.send(b"alpha\r");
    root.until("alpha reply");
    root.send(b"\x04");
    root.finish(0);
    let mut outside = Pty::start(tmp.path(), &["--config", other.to_str().unwrap()]);
    outside.until("Session:");
    outside.send(b"beta\r");
    outside.until("beta reply");
    outside.send(b"\x04");
    outside.finish(0);
    let sessions = tmp.path().join("state/harness/sessions");
    let paths: Vec<_> = fs::read_dir(&sessions)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(paths.len(), 2);
    let project_text = project.to_str().unwrap();
    let b = paths
        .iter()
        .find(|path| session_cwd(path) == project_text)
        .unwrap()
        .clone();
    let a = paths
        .iter()
        .find(|path| session_cwd(path) != project_text)
        .unwrap()
        .clone();
    // Ctrl-P, Session lists both and resumes the newest in its own directory.
    let mut picker = Pty::start(tmp.path(), &[]);
    picker.until("Session:");
    picker.send(b"\x10");
    picker.until("> Profile");
    picker.send(b"\x1b[B\x1b[B\r");
    picker.until(project_text);
    assert!(
        !picker.frame().contains("beta reply"),
        "the picker loaded history: {}",
        picker.frame()
    );
    picker.send(b"\r");
    picker.until("beta reply");
    // A profile reload keeps the session's directory instead of starting over.
    picker.send(b"/profile fixture\r");
    picker.until("Profile fixture");
    assert!(
        !picker.frame().contains("new session"),
        "profile reload moved the resumed session: {}",
        picker.frame()
    );
    picker.send(b"delta\r");
    picker.until("delta reply");
    picker.send(b"\x04");
    picker.finish(0);
    assert_eq!(
        fs::read_dir(&sessions).unwrap().count(),
        2,
        "resuming created a session"
    );
    let records = log(&b);
    assert_eq!(
        records
            .iter()
            .find(|record| record["type"] == "policy")
            .unwrap()["cwd"],
        project_text
    );
    assert!(
        records
            .iter()
            .any(|record| record["message"]["content"] == "delta")
    );
    assert!(
        !log(&a)
            .iter()
            .any(|record| record["message"]["content"] == "delta")
    );
    // --session-id resolves one directory name under the sessions root.
    let mut by_id = Pty::start(tmp.path(), &["--session-id", &session_id(&b)]);
    by_id.until("beta reply");
    by_id.send(b"\x04");
    by_id.finish(0);
    // An unknown ID fails before the terminal changes.
    let mut missing = Pty::start(tmp.path(), &["--session-id", "missing"]);
    missing.until("UnknownSession");
    assert_eq!(missing.wait_code(), 1);
    assert!(!missing.output.contains("\x1b[?1049h"));
    assert_eq!(peer.finish().len(), 4);
}

#[test]
fn nonterminal_and_missing_configuration_fail_without_network_or_sessions() {
    let tmp = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_harness"))
        .env("HOME", tmp.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("TuiRequiresTerminal"));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until("MissingConfiguration");
    assert!(!tui.output.contains("\x1b[?1049h"));
    assert!(!tmp.path().join("state").exists());
}

#[test]
fn failed_stream_remains_visible_but_is_not_replayed_on_next_turn() {
    let tmp = tempfile::tempdir().unwrap();
    let partial = response(&events(&[
        json!({"choices":[{"index":0,"delta":{"content":"provisional-only"},"finish_reason":null}]}),
    ]));
    let peer = Peer::start(vec![partial, chat(None, "recovered reply")]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until("Session:");
    tui.send(b"first\r");
    tui.until("Turn failed: IncompleteStream");
    assert!(tui.frame().contains("provisional-only"));
    assert!(tui.frame().contains("cost: unavailable"));
    tui.output.clear();
    tui.send(b"second\r");
    tui.until("recovered reply");
    tui.send(b"\x04");
    tui.finish(0);
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    assert!(!String::from_utf8_lossy(&requests[1].body).contains("provisional-only"));
}

#[test]
fn reasoning_streams_dim_above_the_answer_and_is_replayed() {
    let tmp = tempfile::tempdir().unwrap();
    let stream = response(
        &(events(&[
            json!({"choices":[{"index":0,"delta":{"reasoning":"weighing options"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"content":"chosen answer"},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":10,"total_tokens":110}}),
        ]) + "data: [DONE]\n\n"),
    );
    let peer = Peer::start(vec![stream, chat(None, "second reply")]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until("Session:");
    tui.send(b"think\r");
    tui.until("chosen answer");
    let frame = tui.frame().to_owned();
    assert!(frame.contains("\x1b[2mweighing options"), "{frame}");
    assert!(
        frame.find("weighing options").unwrap() < frame.find("chosen answer").unwrap(),
        "{frame}"
    );
    // The trace is stored with the assistant message and echoed back on the
    // next request; the refreshed view does not render stored reasoning yet.
    tui.output.clear();
    tui.send(b"next\r");
    tui.until("second reply");
    assert!(!tui.frame().contains("weighing options"), "{}", tui.frame());
    tui.send(b"\x04");
    tui.finish(0);
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    assert!(String::from_utf8_lossy(&requests[1].body).contains("weighing options"));
}

#[test]
fn profile_default_effort_picker_and_slash_command_change_requests() {
    let tmp = tempfile::tempdir().unwrap();
    let peer = Peer::start(vec![
        chat(None, "one reply"),
        chat(None, "two reply"),
        chat(None, "three reply"),
    ]);
    let dir = tmp.path().join("config/harness");
    fs::create_dir_all(&dir).unwrap();
    write(
        &dir.join("config.json"),
        json!({
            "profiles": {"fixture": {
                "endpoint": format!("{}/model", peer.url),
                "model": "fixture",
                "reasoning_effort": "medium"
            }},
            "allow_http": true,
            "cwd": tmp.path(),
            "policy": "policy.json"
        }),
    );
    write(
        &dir.join("policy.json"),
        json!({"version":1,"fallback":"allow","fragments":[]}),
    );
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until("Session:");
    tui.send(b"one\r");
    tui.until("one reply");
    // Ctrl-E opens the effort picker on the profile default; one Up is low.
    tui.send(b"\x05");
    tui.until("> medium");
    tui.send(b"\x1b[A\r");
    tui.until("Reasoning effort low");
    tui.send(b"two\r");
    tui.until("two reply");
    tui.send(b"/effort off\r");
    tui.until("Reasoning effort default");
    tui.send(b"three\r");
    tui.until("three reply");
    tui.send(b"\x04");
    tui.finish(0);
    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    let bodies: Vec<String> = requests
        .iter()
        .map(|request| String::from_utf8_lossy(&request.body).into_owned())
        .collect();
    assert!(
        bodies[0].contains(r#""reasoning_effort":"medium""#),
        "{}",
        bodies[0]
    );
    assert!(
        bodies[1].contains(r#""reasoning_effort":"low""#),
        "{}",
        bodies[1]
    );
    assert!(!bodies[2].contains("reasoning_effort"), "{}", bodies[2]);
    assert_eq!(
        fs::read_dir(tmp.path().join("state/harness/sessions"))
            .unwrap()
            .count(),
        1,
        "effort changes must not start a new session"
    );
}

#[test]
fn effort_flag_overrides_the_profile_default() {
    let tmp = tempfile::tempdir().unwrap();
    let peer = Peer::start(vec![chat(None, "flagged reply")]);
    let dir = tmp.path().join("config/harness");
    fs::create_dir_all(&dir).unwrap();
    write(
        &dir.join("config.json"),
        json!({
            "profiles": {"fixture": {
                "endpoint": format!("{}/model", peer.url),
                "model": "fixture",
                "reasoning_effort": "medium"
            }},
            "allow_http": true,
            "cwd": tmp.path(),
            "policy": "policy.json"
        }),
    );
    write(
        &dir.join("policy.json"),
        json!({"version":1,"fallback":"allow","fragments":[]}),
    );
    let mut tui = Pty::start(tmp.path(), &["--effort", "high"]);
    tui.until("Session:");
    tui.send(b"one\r");
    tui.until("flagged reply");
    tui.send(b"\x04");
    tui.finish(0);
    let requests = peer.finish();
    assert_eq!(requests.len(), 1);
    let body = String::from_utf8_lossy(&requests[0].body);
    assert!(body.contains(r#""reasoning_effort":"high""#), "{body}");
    assert!(!body.contains(r#""reasoning_effort":"medium""#), "{body}");
}

#[test]
fn effort_allowlist_bounds_the_picker_and_cost_uses_cache_rates() {
    let tmp = tempfile::tempdir().unwrap();
    let cached = response(
        &(events(&[
            json!({"choices":[{"index":0,"delta":{"content":"cached reply"},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":100,"total_tokens":1100,"prompt_tokens_details":{"cached_tokens":400}}}),
        ]) + "data: [DONE]\n\n"),
    );
    let peer = Peer::start(vec![cached, chat(None, "second reply")]);
    let dir = tmp.path().join("config/harness");
    fs::create_dir_all(&dir).unwrap();
    write(
        &dir.join("config.json"),
        json!({
            "profiles": {"fixture": {
                "endpoint": format!("{}/model", peer.url),
                "model": "fixture",
                "reasoning_effort": "low",
                "reasoning_efforts": ["low", "high"],
                "cost": {
                    "input_usd_per_million": 1.0,
                    "output_usd_per_million": 2.0,
                    "cache_read_usd_per_million": 0.5
                }
            }},
            "allow_http": true,
            "cwd": tmp.path(),
            "policy": "policy.json"
        }),
    );
    write(
        &dir.join("policy.json"),
        json!({"version":1,"fallback":"allow","fragments":[]}),
    );
    write(
        &dir.join("tui.json"),
        json!({"version":1,"status_bar":["cost"]}),
    );
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until("Session:");
    tui.send(b"one\r");
    // 600 uncached * 1 + 400 read * 0.5 + 100 out * 2 = $0.0010.
    tui.until("cost est: $0.0010");
    // Ctrl-P opens the menu; Down+Enter opens the profile's effort allowlist.
    tui.send(b"\x10");
    tui.until("> Profile");
    tui.send(b"\x1b[B\r");
    tui.until("> low");
    assert!(!tui.frame().contains("medium"), "{}", tui.frame());
    tui.send(b"\x1b[B\r");
    tui.until("Reasoning effort high");
    tui.send(b"/effort max\r");
    tui.until("InvalidEffort");
    tui.send(b"two\r");
    // 1600 uncached + 400 read * 0.5 + 200 out * 2 over both turns.
    tui.until("cost est: $0.0022");
    tui.send(b"\x04");
    tui.finish(0);
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    let bodies: Vec<String> = requests
        .iter()
        .map(|request| String::from_utf8_lossy(&request.body).into_owned())
        .collect();
    assert!(
        bodies[0].contains(r#""reasoning_effort":"low""#),
        "{}",
        bodies[0]
    );
    assert!(
        bodies[1].contains(r#""reasoning_effort":"high""#),
        "{}",
        bodies[1]
    );
}

#[test]
fn provider_reported_cost_is_displayed_and_persists() {
    let tmp = tempfile::tempdir().unwrap();
    let peer = Peer::start(vec![response(
        &(events(&[
            json!({"choices":[{"index":0,"delta":{"content":"costed reply"},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":100,"total_tokens":1100,"cost":0.0042}}),
        ]) + "data: [DONE]\n\n"),
    )]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    // Provider-reported cost wins over the profile's local rates.
    write(
        &tmp.path().join("config/harness/tui.json"),
        json!({"version":1}),
    );
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until("Session:");
    tui.send(b"one\r");
    tui.until("cost: $0.0042");
    tui.send(b"\x04");
    tui.finish(0);
    assert_eq!(peer.finish().len(), 1);
    let path = session_path(tmp.path());
    let mut reopened = Pty::start(tmp.path(), &["--session", path.to_str().unwrap()]);
    reopened.until("cost: $0.0042");
    reopened.send(b"\x04");
    reopened.finish(0);
}
