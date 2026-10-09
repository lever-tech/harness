mod support;
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::{ffi::OsStringExt, process::CommandExt},
    path::Path,
    process::{Child, Stdio},
    thread,
    time::{Duration, Instant},
};
use support::{Peer, events, response, write};

struct Pty {
    master: File,
    /// Held so the terminal outlives the child and stays readable.
    _slave: File,
    child: Child,
    before: libc::termios,
    output: String,
    /// Output before this offset has been matched; `until` searches after it.
    mark: usize,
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
        let editor = root.join("editor.sh");
        if !editor.exists() {
            fs::write(&editor, "printf 'from editor\\n' >> \"$1\"\n").unwrap();
        }
        let before = termios(&master);
        let mut command = support::lh(root);
        command
            .args(args)
            .env("TERM", "xterm-256color")
            .env("PAGER", "cat")
            // The editor is shell text that receives the file as `$1`.
            .env("VISUAL", "sh \"$HOME/editor.sh\"")
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
        // Give the child its own session and make the pty its controlling
        // terminal. Otherwise a program that opens `/dev/tty` reaches the test
        // runner's terminal.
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
            _slave: slave,
            child,
            before,
            output: String::new(),
            mark: 0,
        }
    }
    fn send(&mut self, input: &[u8]) {
        self.master.write_all(input).unwrap();
    }
    fn read(&mut self) {
        let mut bytes = [0; 65536];
        loop {
            match self.master.read(&mut bytes) {
                Ok(0) => break,
                Ok(n) => self.output.push_str(&String::from_utf8_lossy(&bytes[..n])),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                // Linux reports EIO once the child closed the terminal.
                Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                Err(error) => panic!("PTY read: {error}"),
            }
        }
    }
    /// Wait for `text` after the last match and move past it.
    fn until(&mut self, text: &str) {
        let deadline = Instant::now() + support::HANG;
        loop {
            self.read();
            if let Some(end) = find(&self.output[self.mark..], text) {
                self.mark += end;
                return;
            }
            assert!(
                Instant::now() < deadline,
                "missing {text:?}: {:?}",
                &self.output[self.mark..]
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
    /// Wait until the latest complete redraw shows no running turn.
    fn idle(&mut self) {
        let deadline = Instant::now() + support::HANG;
        loop {
            self.read();
            let frame = self.output.rsplit("\x1b[?25l").next().unwrap_or("");
            if frame.contains("\x1b[?25h")
                && ![
                    " · working",
                    " · thinking",
                    " · retrying",
                    " · compacting",
                    " · cancelling",
                ]
                .iter()
                .any(|activity| find(frame, activity).is_some())
            {
                self.mark = self.output.len();
                return;
            }
            assert!(Instant::now() < deadline, "still busy: {frame:?}");
            thread::sleep(Duration::from_millis(10));
        }
    }
    /// Send a prompt from Insert mode and wait for the turn to end on `reply`.
    fn turn(&mut self, prompt: &str, reply: &str) {
        self.send(format!("{prompt}\r").as_bytes());
        self.until(reply);
        self.idle();
    }
    fn finish(&mut self, code: i32) {
        assert_eq!(self.wait_code(), code, "{}", self.output);
        let after = termios(&self.master);
        assert_eq!(after.c_lflag, self.before.c_lflag, "raw mode not restored");
        assert_eq!(after.c_iflag, self.before.c_iflag);
        assert_eq!(after.c_oflag, self.before.c_oflag);
        assert!(
            self.output.contains("\x1b[?2004l"),
            "bracketed paste not restored"
        );
        assert!(
            self.output.contains("\x1b[<1u"),
            "keyboard protocol not restored"
        );
        let (saved, restored) = (
            self.output.rfind("\x1b[22;0t"),
            self.output.rfind("\x1b[23;0t"),
        );
        assert!(
            saved.is_some() && restored > saved,
            "window title not restored"
        );
        assert!(
            !self.output.contains("\x1b[?1049h"),
            "the UI must stay in the normal screen"
        );
    }
    /// Wait for exit and return the code. Terminal restoration is not implied:
    /// a failure before raw mode never changed it.
    fn wait_code(&mut self) -> i32 {
        let deadline = Instant::now() + support::HANG;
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
        // A process exits only once its terminal output is read.
        let deadline = Instant::now() + support::HANG;
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
            self.read();
            thread::sleep(Duration::from_millis(10));
        }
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
fn configure(root: &Path, endpoint: &str) {
    let dir = root.join("config/lh");
    fs::create_dir_all(&dir).unwrap();
    write(
        &dir.join("config.json"),
        support::config(
            json!({"version":1,"endpoint":endpoint,"model":"fixture","allow_http":true,"cwd":root,"policy":"policy.json",
                   // A window for the status line, with a threshold that no
                   // test reaches, so the fixture is coherent and silent; the
                   // compaction tests set their own.
                   "context_tokens":10000,"compact_threshold":1000000000,
                   "cost":{"input_usd_per_million":1.0,"output_usd_per_million":2.0},
                   "colors":{"background":"#000000"}}),
        ),
    );
    write(
        &dir.join("policy.json"),
        json!({"version":1,"fallback":"allow","fragments":[]}),
    );
}
fn chat(command: Option<&str>, text: &str) -> Vec<u8> {
    let delta = match command {
        Some(command) => {
            json!({"content":text,"tool_calls":[{"index":0,"id":"tool-1","type":"function","function":{"name":"shell","arguments":json!({"command":command}).to_string()}}]})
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

/// A pipe a command waits on: `cat gate`, run in `dir`, ends once [`open`]
/// is called.
fn gate(dir: &Path) {
    let path = std::ffi::CString::new(dir.join("gate").into_os_string().into_vec()).unwrap();
    // SAFETY: a valid C string and a plain mode.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}
fn open(dir: &Path) {
    fs::write(dir.join("gate"), "").unwrap();
}

fn batch(commands: &[(&str, &str)]) -> Vec<u8> {
    let calls: Vec<_> = commands.iter().enumerate().map(|(index, (id, command))| {
        json!({"index":index,"id":id,"type":"function","function":{"name":"shell","arguments":json!({"command":command,"timeout_s":2}).to_string()}})
    }).collect();
    response(
        &(events(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]}),
        ]) + "data: [DONE]\n\n"),
    )
}
/// The local date the UI shows for a session the test clock started, from
/// the same `libc` call.
fn today() -> String {
    // SAFETY: localtime_r writes the broken-down time it is given.
    unsafe {
        let seconds = (lh::clock::TEST_START_MS / 1000) as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        assert!(!libc::localtime_r(&raw const seconds, &mut tm).is_null());
        format!(
            "{:04}-{:02}-{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday
        )
    }
}
fn session_path(root: &Path) -> std::path::PathBuf {
    fs::read_dir(root.join("state/lh/sessions"))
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
    support::records(&path.join("conversation.jsonl"))
}
/// The settings a session's log holds last.
/// Each tool result's status and skip reason.
fn statuses(records: &[Value]) -> Vec<(Option<&str>, Option<&str>)> {
    (records.iter().map(|v| &v["message"]["result"]))
        .filter(|r| r.is_object())
        .map(|r| (r["status"].as_str(), r["reason"].as_str()))
        .collect()
}
fn settings(path: &Path) -> Value {
    let log = log(path);
    let last = log
        .iter()
        .rev()
        .find_map(|record| match record["type"].as_str() {
            Some("settings") => Some(record.clone()),
            Some("started") => Some(record["settings"].clone()),
            _ => None,
        });
    last.unwrap()
}

/// A fresh session is ready once its first redraw is out.
/// Where `text` ends in `output`. Color and style codes between its
/// characters are skipped, unless `text` has escapes of its own.
fn find(output: &str, text: &str) -> Option<usize> {
    if text.contains('\x1b') {
        return output.find(text).map(|at| at + text.len());
    }
    let (mut plain, mut ends) = (String::new(), Vec::new());
    let mut at = 0;
    while let Some(ch) = output[at..].chars().next() {
        let code = output[at..].strip_prefix("\x1b[").and_then(|rest| {
            let length = rest.find(|c: char| !c.is_ascii_digit() && c != ';')?;
            rest[length..].starts_with('m').then_some(length + 3)
        });
        if let Some(length) = code {
            at += length;
            continue;
        }
        at += ch.len_utf8();
        plain.push(ch);
        ends.extend(std::iter::repeat_n(at, ch.len_utf8()));
    }
    plain.find(text).map(|start| ends[start + text.len() - 1])
}
/// The program and its version, taken from the crate so the tests follow the
/// one value the startup line, the window title, and `--version` share.
const NAME: &str = lh::NAME;
/// A fresh TUI is ready once its startup line, `NAME · <id>`, is out.
fn ready() -> String {
    format!("{NAME} \u{b7} ")
}

#[test]
fn approval_is_explicit_once_only_and_deny_continues_without_changing_policy() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![
        batch(&[
            ("one", "mkdir once"),
            ("two", "mkdir once"),
            ("three", "touch never"),
        ]),
        chat(None, "approval completed"),
    ]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let policy = tmp.path().join("config/lh/policy.json");
    write(
        &policy,
        json!({"version":1,"fallback":"ask","fragments":[]}),
    );
    let original_policy = fs::read(&policy).unwrap();
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b"request\r");
    tui.until("? mkdir once");
    tui.until("timeout 2s");
    tui.until("y runs it once");
    let path = session_path(tmp.path());
    assert!(!path.join("tool-0.bin").exists());
    assert!(!log(&path).iter().any(|v| v["type"] == "policy"));
    // A key counts once the question has stood a moment; the unit tests show
    // that typing and pastes before then do not.
    support::advance(tmp.path(), Duration::from_secs(1));
    tui.send(b"y");
    // Redraws repeat the first question until the call is done: match the
    // second one only after the line of the finished call.
    tui.until(":tool 0 mkdir once");
    tui.until("? mkdir once");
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
    support::advance(tmp.path(), Duration::from_secs(1));
    tui.send(b"n");
    tui.until("$ mkdir once  not run: the user declined");
    tui.until("? touch never");
    support::advance(tmp.path(), Duration::from_secs(1));
    tui.send(b"n");
    tui.until("approval completed");
    tui.idle();
    tui.send(b"\x04");
    tui.finish(0);
    assert!(!tmp.path().join("never").exists());
    assert_eq!(fs::read(&policy).unwrap(), original_policy);
    let records = log(&path);
    let policies: Vec<_> = records.iter().filter(|v| v["type"] == "policy").collect();
    assert_eq!(policies.len(), 3);
    assert_eq!(policies[0]["decision"]["action"], "ask");
    assert_eq!(policies[0]["approval"], "allow_once");
    assert!(policies[1..].iter().all(|v| v["approval"] == "deny"));
    let declined = (Some("skipped"), Some("declined"));
    assert_eq!(
        statuses(&records),
        [(Some("exited"), None), declined, declined]
    );
    let original = fs::read(path.join("conversation.jsonl")).unwrap();
    let mut reopened = Pty::start(tmp.path(), &["--session", path.to_str().unwrap()]);
    reopened.until(&ready());
    reopened.until("approval completed");
    reopened.idle();
    assert!(
        !reopened.output.contains("y runs it once"),
        "history is not a live permission request"
    );
    reopened.send(b"\x04");
    reopened.finish(0);
    assert_eq!(fs::read(path.join("conversation.jsonl")).unwrap(), original);
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    let body = String::from_utf8_lossy(&requests[1].body);
    assert!(body.contains("not run: the user declined"));
    // An approved call looks like any other to the model.
    assert!(!body.contains("approv"), "{body}");
}

#[test]
fn cancel_or_exit_while_awaiting_approval_never_executes_and_closes_batch() {
    for action in ["ctrl-c", "esc", "exit", "signal"] {
        let tmp = support::tempdir();
        let peer = Peer::start(vec![batch(&[
            ("one", "touch never"),
            ("two", "touch later"),
        ])]);
        configure(tmp.path(), &format!("{}/model", peer.url));
        write(
            &tmp.path().join("config/lh/policy.json"),
            json!({"version":1,"fallback":"ask","fragments":[]}),
        );
        let mut tui = Pty::start(tmp.path(), &[]);
        tui.until(&ready());
        tui.send(b"request\r");
        tui.until("y runs it once");
        let path = session_path(tmp.path());
        match action {
            "ctrl-c" | "esc" => {
                // Cancelling needs no guard delay.
                tui.send(if action == "esc" { b"\x1b" } else { b"\x03" });
                tui.until("cancelled · ");
                tui.idle();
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
        assert_eq!(policies.len(), 2, "{action}");
        assert_eq!(policies[0]["approval"], "cancelled");
        let not_run = (Some("skipped"), Some("not_run"));
        assert_eq!(statuses(&records), [not_run, not_run], "{action}");
        assert_eq!(peer.finish().len(), 1);
    }
}

#[test]
fn policy_deny_never_offers_an_override() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![
        chat(Some("touch never"), "Checking."),
        chat(None, "denied as requested"),
    ]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    write(
        &tmp.path().join("config/lh/policy.json"),
        json!({"version":1,"fallback":"deny","fragments":[]}),
    );
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.turn("request", "denied as requested");
    assert!(!tui.output.contains("y runs it once"));
    assert!(!tmp.path().join("never").exists());
    tui.send(b"\x04");
    tui.finish(0);
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    assert!(String::from_utf8_lossy(&requests[1].body).contains("not run: denied by policy"));
}

/// A reply that calls `shell` with a description the user must not see.
fn described(command: &str, description: &str) -> Vec<u8> {
    let arguments = json!({"command":command,"description":description}).to_string();
    response(
        &(events(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"tool-1","type":"function","function":{"name":"shell","arguments":arguments}}]},"finish_reason":"tool_calls"}]}),
        ]) + "data: [DONE]\n\n"),
    )
}

#[test]
fn literal_command_mode_shows_the_command_and_not_the_description() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![
        described("printf literal-row", "HIDDEN SENTENCE"),
        chat(None, "done"),
    ]);
    let dir = tmp.path().join("config/lh");
    fs::create_dir_all(&dir).unwrap();
    write(
        &dir.join("config.json"),
        support::config(
            json!({"version":1,"endpoint":format!("{}/model",peer.url),"model":"fixture","allow_http":true,"cwd":tmp.path(),"policy":"policy.json","command_descriptions":false}),
        ),
    );
    write(
        &dir.join("policy.json"),
        json!({"version":1,"fallback":"allow","fragments":[]}),
    );
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.turn("literal", "done");
    assert!(
        find(&tui.output, ":tool 0 printf literal-row").is_some(),
        "{}",
        tui.output
    );
    assert!(
        find(&tui.output, "HIDDEN SENTENCE").is_none(),
        "{}",
        tui.output
    );
    tui.send(b"\x04");
    tui.finish(0);
    peer.finish();
}

#[test]
fn default_flow_streams_shows_output_edits_continues_and_restores_terminal() {
    let tmp = support::tempdir();
    let command = "for w in top b c d; do echo $w-row; done";
    let peer = Peer::start(vec![
        chat(Some(command), "Checking."),
        chat(None, "**plain reply**"),
        chat(None, "second reply"),
    ]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    // Bracketed paste must not submit the embedded newline.
    tui.send(b"\x1b[200~hello\nworld\x1b[201~");
    // Shift-Enter, as the kitty keyboard protocol sends it, adds a newline.
    tui.send(b"\x1b[13;2u!");
    tui.until("!");
    assert!(
        !tmp.path()
            .join("state/lh/sessions")
            .read_dir()
            .unwrap()
            .any(|_| true)
    );
    tui.send(b"\r");
    tui.until("› hello");
    tui.until("Checking.");
    // The finished record leads with :tool, then its metadata, never output.
    tui.until(":tool 0 for w in top");
    tui.until("**plain reply**");
    // Each turn ends with its time, tokens, and cost.
    tui.until("s · 2k in, 200 out · ~$0.0024");
    tui.until("1.1k/10k ctx · ~$0.0024");
    tui.idle();
    // Output is never printed to the chat; `:tool` pages the whole record.
    assert!(!tui.output.contains("top-row"));
    tui.send(b":tool\r");
    tui.until("command: for w in top");
    tui.until("top-row");
    // Bracketed paste comes back on with raw mode, once the pager is done.
    tui.until("\x1b[?2004h");
    tui.idle();
    // Esc edits the conversation and the prompt in $VISUAL; Enter sends.
    tui.send(b"\x1b");
    tui.until("from editor");
    tui.idle();
    tui.send(b"\r");
    tui.until("second reply");
    tui.until("s · 1k in, 100 out · ~$0.0012");
    tui.until("~$0.0036");
    tui.idle();
    let session = session_path(tmp.path());
    tui.send(b"\x04");
    tui.finish(0);
    let id = session.file_name().unwrap().to_str().unwrap();
    assert!(
        tui.output
            .contains(&format!("Resume: lh --session-id {id}\r\n"))
    );
    let captured = peer.finish();
    assert_eq!(captured.len(), 3);
    assert!(String::from_utf8_lossy(&captured[0].body).contains("hello\\nworld\\n!"));
    assert!(String::from_utf8_lossy(&captured[2].body).contains("plain reply"));
    assert!(String::from_utf8_lossy(&captured[2].body).contains("\"from editor\""));
    let before = fs::read(session.join("conversation.jsonl")).unwrap();
    let mut reopened = Pty::start(tmp.path(), &["--session", session.to_str().unwrap()]);
    reopened.until("› hello");
    reopened.until("second reply");
    reopened.until("~$0.0036");
    reopened.idle();
    reopened.send(b"\x04");
    reopened.finish(0);
    assert_eq!(
        before,
        fs::read(session.join("conversation.jsonl")).unwrap(),
        "opening history wrote to it"
    );
}

#[test]
fn a_prompt_sent_while_a_command_runs_joins_the_turn_at_its_next_request() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![
        batch(&[("one", "cat gate")]),
        chat(None, "after the queue"),
    ]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    gate(tmp.path());
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b"first\r");
    tui.until("$ cat gate");
    // Enter while the command runs keeps the prompt and shows it waiting.
    tui.send(b"second\r");
    tui.until("» second");
    // The turn takes it once the command is done, and answers it.
    open(tmp.path());
    tui.until("› second");
    tui.until("after the queue");
    tui.idle();
    tui.send(b"\x04");
    tui.finish(0);
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    let body = String::from_utf8_lossy(&requests[1].body);
    assert!(body.contains("second"), "{body}");
    let session = session_path(tmp.path());
    let users: Vec<_> = (log(&session).iter())
        .filter(|r| r["message"]["role"] == "user")
        .map(|r| r["message"]["content"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(users, ["first", "second"]);
}

#[test]
fn a_prompt_sent_while_the_model_writes_goes_on_in_the_same_turn() {
    use std::{io::Write, net::TcpListener, sync::mpsc, thread};
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (queued, wait) = mpsc::channel();
    let serving = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        support::read_request(&mut socket);
        let piece = events(&[
            json!({"choices":[{"index":0,"delta":{"content":"tick "},"finish_reason":null}]}),
        ]);
        let end = chat(None, "finished");
        let body = piece.repeat(3).into_bytes();
        let mut body = body;
        body.extend_from_slice(&end);
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(head.as_bytes()).unwrap();
        socket.write_all(piece.as_bytes()).unwrap();
        // The rest of the reply comes once the prompt waits for it.
        wait.recv().unwrap();
        for _ in 1..3 {
            socket.write_all(piece.as_bytes()).unwrap();
        }
        socket.write_all(&end).unwrap();
        drop(socket);
        let (mut socket, _) = listener.accept().unwrap();
        let second = support::read_request(&mut socket);
        let _ = socket.write_all(&chat(None, "second reply"));
        second
    });
    let tmp = support::tempdir();
    configure(tmp.path(), &format!("{endpoint}/model"));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b"first\r");
    tui.until("tick");
    // Sent while the reply streams: it waits, then goes on in this turn.
    tui.send(b"second\r");
    tui.until("» second");
    queued.send(()).unwrap();
    tui.until("› second");
    tui.idle();
    tui.send(b"\x04");
    tui.finish(0);
    let second = serving.join().unwrap();
    let body = String::from_utf8_lossy(&second.body);
    assert!(body.contains("second"), "{body}");
    assert!(body.contains("tick tick tick"), "{body}");
}

#[test]
fn cancel_returns_a_queued_prompt_to_the_prompt() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![batch(&[("one", "sleep 10")])]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b"first\r");
    tui.until("$ sleep 10");
    tui.send(b"second\r");
    tui.until("» second");
    tui.send(b"\x03");
    tui.until("cancelled · ");
    tui.until("returned 1 queued prompt");
    // The prompt holds it again, ready to edit or send.
    tui.until("› second");
    tui.idle();
    tui.send(b"\x15\x04");
    tui.finish(0);
    assert_eq!(peer.finish().len(), 1);
}

#[test]
fn a_turn_goes_on_while_the_editor_has_the_terminal() {
    let tmp = support::tempdir();
    let many: Vec<_> = (0..12).map(|n| (format!("c{n}"), "true")).collect();
    let many: Vec<_> = many.iter().map(|(id, c)| (id.as_str(), *c)).collect();
    let peer = Peer::start(vec![
        batch(&[("one", "cat gate")]),
        batch(&many),
        chat(None, "final words"),
    ]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    gate(tmp.path());
    // The editor lets the command finish, then waits for the turn's last
    // reply in the log: more events than the UI's channel holds.
    let editor = "printf '' > \"$HOME/gate\"\nfor i in $(seq 200); do\n\
        grep -rqs 'final w''ords' \"$HOME/state\" && { printf waited > \"$1\"; exit 0; }\n\
        sleep 0.05\ndone\nprintf stalled > \"$1\"\n";
    fs::write(tmp.path().join("editor.sh"), editor).unwrap();
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b"first\r");
    tui.until("$ cat gate");
    tui.send(b"\x1b");
    tui.until("final words");
    tui.until("› waited");
    tui.idle();
    tui.send(b"\x15\x04");
    tui.finish(0);
    assert_eq!(peer.finish().len(), 3);
}

#[test]
fn cancellation_and_sigterm_join_work_and_restore_terminal() {
    for signal in [false, true] {
        let tmp = support::tempdir();
        let peer = Peer::start(vec![chat(Some("sleep 10"), "Waiting.")]);
        configure(tmp.path(), &format!("{}/model", peer.url));
        let mut tui = Pty::start(tmp.path(), &[]);
        tui.until(&ready());
        tui.send(b"wait\r");
        tui.until("$ sleep 10");
        if signal {
            // SAFETY: the test owns this exact unreaped child PID.
            let result = unsafe { libc::kill(tui.child.id() as i32, libc::SIGTERM) };
            assert_eq!(result, 0);
            tui.finish(130);
        } else {
            tui.send(b"\x03");
            tui.until("cancelled · ");
            tui.idle();
            tui.send(b"\x04");
            tui.finish(0);
        }
        assert_eq!(peer.finish().len(), 1);
    }
}

#[test]
fn profile_command_switches_models_and_sessions() {
    let tmp = support::tempdir();
    let first = Peer::start(vec![chat(None, "first reply"), chat(None, "third reply")]);
    let second = Peer::start(vec![chat(None, "second reply")]);
    let dir = tmp.path().join("config/lh");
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
    let sessions = tmp.path().join("state/lh/sessions");
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.turn("one", "first reply");
    tui.send(b":profile\r");
    tui.until("* first");
    tui.until("  second");
    tui.send(b":profile second\r");
    tui.until("profile second");
    tui.until("new session");
    tui.turn("two", "second reply");
    assert_eq!(fs::read_dir(&sessions).unwrap().count(), 2);
    // A routing change starts a new session; the old one stays on disk.
    tui.send(b":profile first\r");
    tui.until("profile first");
    tui.until("new session");
    tui.turn("three", "third reply");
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
fn rewind_drops_the_last_prompt_and_returns_it_for_editing() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![
        chat(None, "alpha reply"),
        chat(None, "beta reply"),
        chat(None, "gamma reply"),
    ]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b":rewind\r");
    tui.until("NothingToRewind");
    tui.turn("alpha", "alpha reply");
    tui.turn("beta", "beta reply");
    tui.send(b":rewind\r");
    tui.until("rewound 1 prompt");
    // The prompt holds "beta"; Ctrl-U clears it before the edited one.
    tui.send(b"\x15");
    tui.turn("gamma", "gamma reply");
    tui.send(b"\x04");
    tui.finish(0);
    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    let last = String::from_utf8_lossy(&requests[2].body);
    assert!(last.contains("alpha reply") && last.contains("gamma"));
    assert!(
        !last.contains("beta"),
        "the dropped prompt was sent: {last}"
    );
    let session = session_path(tmp.path());
    assert!(
        log(&session)
            .iter()
            .any(|r| r == &json!({"type":"edit","messages":[0,1,2]}))
    );
}

#[test]
fn ctrl_z_takes_back_input_without_suspending_and_ctrl_shift_z_puts_it_back() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![chat(None, "alpha reply"), chat(None, "beta reply")]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    // A paste is one change; Ctrl-Z in raw mode is a key, never SIGTSTP.
    tui.send(b"\x1b[200~pasted words\x1b[201~");
    tui.until("pasted words");
    tui.send(b"\x1a");
    tui.send(b"replacement\r");
    tui.until("alpha reply");
    tui.idle();
    // The kitty encoding of Ctrl-Shift-Z puts the same paste back.
    tui.send(b"\x1b[200~pasted words\x1b[201~");
    tui.send(b"\x1a");
    tui.send(b"\x1b[90;6u");
    tui.send(b"\r");
    tui.until("beta reply");
    tui.idle();
    tui.send(b"\x04");
    tui.finish(0);
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    let sent = |index: usize| String::from_utf8_lossy(&requests[index].body).into_owned();
    let first = sent(0);
    assert!(
        first.contains("replacement") && !first.contains("pasted words"),
        "the paste was sent back: {first}"
    );
    let second = sent(1);
    assert!(
        second.contains("pasted words"),
        "the paste was not put back: {second}"
    );
}

#[test]
fn compact_command_keeps_only_its_prompt_and_the_summary() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![
        chat(None, "alpha reply"),
        chat(None, "the summary"),
        chat(None, "beta reply"),
    ]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b":compact\r");
    tui.until("NothingToCompact");
    tui.turn("alpha", "alpha reply");
    tui.send(b":compact keep names\r");
    tui.until("compacted: 2 messages removed");
    tui.idle();
    tui.turn("beta", "beta reply");
    tui.send(b"\x04");
    tui.finish(0);
    let requests = peer.finish();
    let last = String::from_utf8_lossy(&requests[2].body);
    assert!(last.contains("keep names") && last.contains("the summary"));
    assert!(!last.contains("alpha"), "{last}");
}

#[test]
fn escape_edits_the_whole_conversation() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![
        chat(None, "alpha reply"),
        chat(None, "beta reply"),
        chat(None, "gamma reply"),
    ]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.turn("alpha", "alpha reply");
    tui.turn("beta", "beta reply");
    let editor = tmp.path().join("editor.sh");
    // Text without blocks is discarded, even when the editor repeats it.
    fs::write(&editor, "printf 'nothing\\n' > \"$1\"\n").unwrap();
    tui.send(b"\x1b");
    tui.until("edit discarded");
    // A mistake reopens the text with the problem on top; the same text
    // again gives up.
    fs::write(&editor, "printf '::: user 1\\n' > \"$1\"\n").unwrap();
    tui.send(b"\x1b");
    tui.until("edit discarded");
    let session = session_path(tmp.path());
    assert!(!log(&session).iter().any(|r| r["type"] == "edit"));
    fs::write(
        &editor,
        "sed -e 's/^alpha$/ALPHA/' -e 's/^beta reply$/BETA/' \"$1\" > \"$1.new\"\n\
         mv \"$1.new\" \"$1\"\nprintf 'gamma\\n' >> \"$1\"\n",
    )
    .unwrap();
    tui.send(b"\x1b");
    tui.until("edited: 2 changed");
    tui.idle();
    tui.send(b"\r");
    tui.until("gamma reply");
    tui.idle();
    tui.send(b"\x04");
    tui.finish(0);
    let requests = peer.finish();
    let body: Value = serde_json::from_slice(&requests[2].body).unwrap();
    let contents: Vec<_> = body["messages"].as_array().unwrap()[1..]
        .iter()
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert_eq!(contents, ["ALPHA", "alpha reply", "beta", "BETA", "gamma"]);
    let edit = log(&session)
        .into_iter()
        .find(|r| r["type"] == "edit")
        .unwrap();
    assert_eq!(edit["messages"][0], 0);
    assert_eq!(edit["messages"][1]["content"], "ALPHA");
    assert_eq!(edit["messages"][2], 2);
}

#[test]
fn new_command_starts_a_fresh_session_in_the_same_directory() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![chat(None, "alpha reply"), chat(None, "beta reply")]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let sessions = tmp.path().join("state/lh/sessions");
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.turn("alpha", "alpha reply");
    let first = session_path(tmp.path());
    let cwd = session_cwd(&first);
    // `:new` with a name starts the session named, shown in the title now
    // and written beside the log once the first turn creates it.
    tui.send(b":new planning\r");
    tui.until(&format!("\x1b]2;{NAME} · planning\x07"));
    tui.until("new session");
    tui.turn("beta", "beta reply");
    tui.send(b"\x04");
    tui.finish(0);
    assert_eq!(fs::read_dir(&sessions).unwrap().count(), 2);
    let second = fs::read_dir(&sessions)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| *path != first)
        .unwrap();
    assert_eq!(settings(&second)["name"], "planning");
    assert!(log(&second)[0]["created_ms"].as_u64().unwrap() > 0);
    assert_eq!(
        session_cwd(&second),
        cwd,
        ":new moved the working directory"
    );
    let has = |path: &Path, text: &str| {
        log(path)
            .iter()
            .any(|record| record["message"]["content"] == text)
    };
    assert!(has(&first, "alpha") && !has(&first, "beta"));
    assert!(has(&second, "beta") && !has(&second, "alpha"));
    assert_eq!(peer.finish().len(), 2);
}

#[test]
fn cd_moves_the_directory_in_place_without_touching_the_session() {
    let tmp = support::tempdir();
    let sub = tmp.path().join("sub");
    fs::create_dir(&sub).unwrap();
    let peer = Peer::start(vec![
        chat(None, "alpha reply"),
        chat(Some("pwd"), "Checking."),
        chat(None, "delta reply"),
    ]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let sessions = tmp.path().join("state/lh/sessions");
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.turn("alpha", "alpha reply");
    let first = session_path(tmp.path());
    let before = log(&first).len();
    // A relative word is not a path: `:cd` accepts `/`, `~/`, or `./`.
    tui.send(b":cd sub\r");
    tui.until("InvalidPath");
    // A failure names its cause in a note under the prompt.
    tui.send(b":cd ./gone\r");
    tui.until("InvalidDirectory");
    tui.until("path ~/gone");
    // The path forms are folded like a `$` path; the note shows it under HOME.
    tui.send(b":cd ./sub\r");
    tui.until("cwd ~/sub");
    // The same session: no new directory, and the conversation goes on. The
    // command runs in the new directory.
    tui.turn("run it", "delta reply");
    tui.send(b"\x04");
    tui.finish(0);
    assert_eq!(fs::read_dir(&sessions).unwrap().count(), 1);
    let records = log(&first);
    assert!(records.len() > before);
    assert!(records.iter().any(|r| r["message"]["content"] == "run it"));
    // The next call's recorded cwd is the one `:cd` moved to.
    let call = records.iter().find(|r| r["type"] == "policy").unwrap();
    assert_eq!(call["cwd"], sub.to_str().unwrap());
    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    let body: Value = serde_json::from_slice(&requests[2].body).unwrap();
    let system = body["messages"][0]["content"].as_str().unwrap();
    assert!(
        !system.contains(sub.to_str().unwrap()) && !system.contains("Working directory"),
        "the working directory is not injected into the request: {system}"
    );
}

#[test]
fn sessions_resume_and_session_id_use_the_recorded_directory() {
    let tmp = support::tempdir();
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
    let other = tmp.path().join("config/lh/project.json");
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
    root.until(&ready());
    root.turn("alpha", "alpha reply");
    root.send(b"\x04");
    root.finish(0);
    let mut outside = Pty::start(tmp.path(), &["--config", other.to_str().unwrap()]);
    outside.until(&ready());
    outside.turn("beta", "beta reply");
    outside.send(b"\x04");
    outside.finish(0);
    let sessions = tmp.path().join("state/lh/sessions");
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
    // `:resume` lists newest first without loading history: the name an
    // unnamed session does not have, its short id, the day it began, the
    // cwd under the test's HOME, and its model.
    let day = today();
    let mut picker = Pty::start(tmp.path(), &[]);
    picker.until(&ready());
    picker.idle();
    picker.send(b":resume\r");
    picker.until(&format!(
        " 1  -  {}  {day}  ~/project  fixture",
        &session_id(&b)[..8]
    ));
    picker.until(&format!(
        " 2  -  {}  {day}  ~  fixture",
        &session_id(&a)[..8]
    ));
    picker.idle();
    assert!(
        !picker.output.contains("beta reply"),
        "listing loaded history"
    );
    picker.send(b":resume 1\r");
    picker.until("beta reply");
    // A profile reload keeps the session's directory instead of starting over.
    picker.send(b":profile fixture\r");
    picker.until("profile fixture");
    picker.idle();
    assert!(
        !picker.output[picker.output.rfind("beta reply").unwrap()..].contains("new session"),
        "profile reload moved the resumed session"
    );
    picker.turn("delta", "delta reply");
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
    by_id.idle();
    by_id.send(b"\x04");
    by_id.finish(0);
    // An unknown ID fails before the terminal changes.
    let mut missing = Pty::start(tmp.path(), &["--session-id", "missing"]);
    missing.until("UnknownSession");
    assert_eq!(missing.wait_code(), 1);
    assert!(!missing.output.contains("\x1b[?2004h"));
    assert_eq!(peer.finish().len(), 4);
}

#[test]
fn a_name_can_be_given_while_a_call_runs() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![
        batch(&[("one", "cat gate")]),
        chat(None, "after the call"),
    ]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    gate(tmp.path());
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b"run it\r");
    // The call is running: `:name` is not a change the turn holds.
    tui.until("$ cat gate");
    tui.send(b":name during\r");
    tui.until(&format!("\x1b]2;{NAME} · during\x07"));
    tui.until("name during");
    open(tmp.path());
    tui.until("after the call");
    tui.send(b"\x04");
    tui.finish(0);
    assert_eq!(settings(&session_path(tmp.path()))["name"], "during");
    peer.finish();
}

#[test]
fn a_session_name_shows_in_the_status_line_the_title_and_the_picker() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![
        chat(None, "first reply"),
        chat(None, "second reply"),
        chat(None, "third reply"),
    ]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &["--name", "parser"]);
    // The name is in the title and on the badge before anything was sent:
    // the row's background sets its text, and the accent the badge.
    tui.until(&format!("\x1b]2;{NAME} · parser\x07"));
    tui.until("\x1b[48;2;0;0;0m\x1b[39m\x1b[38;2;0;0;0m\x1b[48;5;3m parser \x1b[48;2;0;0;0m\x1b[38;5;8m · ");
    // A bad name is refused before the session exists too: it is never
    // shown, so nothing could be saved that would not load back.
    tui.send(b":name .hidden\r");
    // The error is reported, and the badge still carries the name that was
    // good: the failed name reached neither the record nor the screen.
    tui.until("InvalidName");
    tui.until("\x1b[38;2;0;0;0m\x1b[48;5;3m parser \x1b[48;2;0;0;0m");
    tui.turn("one", "first reply");
    let sessions = tmp.path().join("state/lh/sessions");
    let path = session_path(tmp.path());
    // The turn's settings carry the name; the header the date it began.
    assert_eq!(settings(&path)["name"], "parser");
    assert!(log(&path)[0]["created_ms"].as_u64().unwrap() > 0);
    // `:name` renames now, with a note; the status line and the title
    // follow. The title is written before the note of the same redraw.
    tui.send(b":name planning\r");
    tui.until(&format!("\x1b]2;{NAME} · planning\x07"));
    tui.until("name planning");
    // A name with spaces is the rest of the line.
    tui.send(b":name MiMo V2.6 Pro [EXPENSIVE]\r");
    tui.until(&format!("\x1b]2;{NAME} · MiMo V2.6 Pro [EXPENSIVE]\x07"));
    tui.until("name MiMo V2.6 Pro [EXPENSIVE]");
    // Clearing takes the badge and the title back to plain.
    tui.send(b":name\r");
    tui.until(&format!("\x1b]2;{NAME}\x07"));
    tui.until("name cleared");
    // An invalid name is refused, and changes nothing.
    tui.send(b":name .hidden\r");
    tui.until("InvalidName");
    assert_eq!(settings(&path)["name"], Value::Null);
    tui.send(b":name final\r");
    tui.until(&format!("\x1b]2;{NAME} · final\x07"));
    tui.until("name final");
    tui.turn("two", "second reply");
    tui.send(b"\x04");
    tui.finish(0);
    // The picker shows the name, and the renamed session resumes by name.
    let mut picker = Pty::start(tmp.path(), &[]);
    picker.until(&ready());
    picker.idle();
    picker.send(b":resume\r");
    picker.until(&format!(
        " 1  final  {}  {}  ~  fixture",
        &session_id(&path)[..8],
        today()
    ));
    picker.idle();
    // A name waiting for the unsaved session stays with it: resuming
    // another does not rename that one.
    picker.send(b":name stray\r");
    picker.until("name stray");
    // Resuming keeps the name: a second name on it replaces the first.
    picker.send(b":resume 1\r");
    // The resumed session's name is back in the title and the badge.
    picker.until(&format!("\x1b]2;{NAME} · final\x07"));
    picker.until("first reply");
    picker.send(b":name again\r");
    picker.until(&format!("\x1b]2;{NAME} · again\x07"));
    picker.until("name again");
    picker.turn("three", "third reply");
    picker.send(b"\x04");
    picker.finish(0);
    let records = log(&path);
    assert!(
        records
            .iter()
            .any(|record| record["message"]["content"] == "three"),
        "the rename must not start a new session"
    );
    assert_eq!(fs::read_dir(&sessions).unwrap().count(), 1);
    assert_eq!(settings(&path)["name"], "again");
    // `--name` renames a session that already exists, as the UI opens it.
    let mut renamed = Pty::start(
        tmp.path(),
        &["--session-id", &session_id(&path), "--name", "titled"],
    );
    renamed.until(&format!("\x1b]2;{NAME} · titled\x07"));
    renamed.until("third reply");
    renamed.send(b"\x04");
    renamed.finish(0);
    assert_eq!(settings(&path)["name"], "titled");
    assert_eq!(fs::read_dir(&sessions).unwrap().count(), 1);
    // A name is a label, never sent.
    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    for request in requests {
        let body = String::from_utf8_lossy(&request.body);
        assert!(
            !body.contains("parser") && !body.contains("again"),
            "{body}"
        );
    }
}

/// The line that opens a session, and the keys hinted in the empty prompt
/// only until anything is written.
#[test]
fn the_startup_line_names_the_program_its_version_and_the_session() {
    let tmp = support::tempdir();
    // Nothing is sent, so no request reaches this endpoint.
    configure(tmp.path(), "http://127.0.0.1:1/model");
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    // The line is the program and its version, then this session's id, on
    // stdout: no placeholder ever stands in for a value. Nothing is on disk
    // yet, so the id comes from the line itself. The name reads in the
    // accent and the session in gray, over the configured background: the
    // pty's own config leaves all three at their defaults.
    let banner = tui.output.split("\r\n").next().unwrap();
    let (name, id) = banner.rsplit_once(" \u{b7} ").unwrap();
    assert_eq!(
        name,
        format!("\x1b[48;2;0;0;0m\x1b[38;5;3m{NAME}\x1b[38;5;8m")
    );
    let id = id
        .strip_prefix("\x1b[38;5;8m")
        .and_then(|id| id.strip_suffix("\x1b[K\x1b[0m"))
        .expect("the session in gray, then a reset");
    assert_eq!(id.len(), 8);
    // The empty prompt is blank, with no placeholder; a draft shows, and
    // erasing it leaves the prompt blank again.
    tui.until("\u{203a} ");
    tui.send(b"a draft");
    tui.until("\u{203a} a draft");
    tui.send(b"\x08\x08\x08\x08\x08\x08\x08");
    tui.idle();
    assert!(
        !tui.output.contains("enter sends"),
        "the empty prompt never hints keys"
    );
    tui.send(b"\x04");
    tui.finish(0);
}

#[test]
fn nonterminal_and_missing_configuration_fail_without_network_or_sessions() {
    let tmp = support::tempdir();
    let output = support::lh(tmp.path()).output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("TuiRequiresTerminal"));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until("MissingConfiguration");
    assert!(!tui.output.contains("\x1b[?2004h"));
    assert!(!tmp.path().join("state").exists());
}

#[test]
fn broken_stream_text_stays_visible_and_is_continued() {
    let tmp = support::tempdir();
    let partial = response(&events(&[
        json!({"choices":[{"index":0,"delta":{"content":"provisional-only"},"finish_reason":null}]}),
    ]));
    let peer = Peer::start(vec![partial, chat(None, "recovered reply")]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b"first\r");
    tui.until("provisional-only");
    tui.until("recovered reply");
    tui.idle();
    tui.send(b"\x04");
    tui.finish(0);
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    assert!(String::from_utf8_lossy(&requests[1].body).contains("provisional-only"));
}

#[test]
fn thinking_is_shown_dim_on_request_and_sent_back() {
    let tmp = support::tempdir();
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
    tui.until(&ready());
    tui.send(b":thinking\r");
    tui.until("thinking shown");
    tui.send(b"think\r");
    tui.until("\x1b[38;5;8mweighing options");
    tui.until("chosen answer");
    tui.idle();
    // The trace is stored with the assistant message and echoed back on the
    // next request.
    tui.turn("next", "second reply");
    tui.send(b"\x04");
    tui.finish(0);
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    assert!(String::from_utf8_lossy(&requests[1].body).contains("weighing options"));
}

#[test]
fn hidden_thinking_leaves_one_collapsed_line() {
    let tmp = support::tempdir();
    let stream = response(
        &(events(&[
            json!({"choices":[{"index":0,"delta":{"reasoning":"weighing options"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"content":"chosen answer"},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":10,"reasoning_tokens":4,"total_tokens":110}}),
        ]) + "data: [DONE]\n\n"),
    );
    let peer = Peer::start(vec![stream, chat(None, "second reply")]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.turn("think", "chosen answer");
    // Hidden by default: the trace never streams; the reply's history keeps
    // one gray line for the work, with the time the deltas took.
    assert!(tui.output.contains("thoughts \u{b7} "), "{}", tui.output);
    assert!(!tui.output.contains("weighing options"), "{}", tui.output);
    // The trace is still stored with the assistant message and echoed back
    // on the next request.
    tui.turn("next", "second reply");
    tui.send(b"\x04");
    tui.finish(0);
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    assert!(String::from_utf8_lossy(&requests[1].body).contains("weighing options"));
}

#[test]
fn profile_default_and_effort_command_change_requests() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![
        chat(None, "one reply"),
        chat(None, "two reply"),
        chat(None, "three reply"),
    ]);
    let dir = tmp.path().join("config/lh");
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
    tui.until(&ready());
    tui.turn("one", "one reply");
    tui.send(b":effort\r");
    tui.until("* medium");
    tui.send(b":effort low\r");
    tui.until("effort low");
    tui.until("fixture low");
    tui.turn("two", "two reply");
    tui.send(b":effort default\r");
    tui.turn("three", "three reply");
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
        fs::read_dir(tmp.path().join("state/lh/sessions"))
            .unwrap()
            .count(),
        1,
        "effort changes must not start a new session"
    );
}

#[test]
fn effort_flag_overrides_the_profile_default() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![chat(None, "flagged reply")]);
    let dir = tmp.path().join("config/lh");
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
    tui.until(&ready());
    tui.turn("one", "flagged reply");
    tui.send(b"\x04");
    tui.finish(0);
    let requests = peer.finish();
    assert_eq!(requests.len(), 1);
    let body = String::from_utf8_lossy(&requests[0].body);
    assert!(body.contains(r#""reasoning_effort":"high""#), "{body}");
    assert!(!body.contains(r#""reasoning_effort":"medium""#), "{body}");
}

#[test]
fn effort_allowlist_bounds_the_list_and_cost_uses_cache_rates() {
    let tmp = support::tempdir();
    let cached = response(
        &(events(&[
            json!({"choices":[{"index":0,"delta":{"content":"cached reply"},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":100,"total_tokens":1100,"prompt_tokens_details":{"cached_tokens":400}}}),
        ]) + "data: [DONE]\n\n"),
    );
    let peer = Peer::start(vec![cached, chat(None, "second reply")]);
    let dir = tmp.path().join("config/lh");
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
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b"one\r");
    // 600 uncached * 1 + 400 read * 0.5 + 100 out * 2 = $0.001.
    tui.until("~$0.001");
    tui.idle();
    let start = tui.output.len();
    tui.send(b":effort\r");
    tui.until("* low");
    tui.until("  high");
    tui.idle();
    assert!(!tui.output[start..].contains("medium"));
    tui.send(b":effort high\r:effort max\r");
    tui.until("InvalidEffort");
    tui.send(b"two\r");
    // 1600 uncached + 400 read * 0.5 + 200 out * 2 over both turns.
    tui.until("~$0.0022");
    tui.idle();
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
    let tmp = support::tempdir();
    let peer = Peer::start(vec![response(
        &(events(&[
            json!({"choices":[{"index":0,"delta":{"content":"costed reply"},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":100,"total_tokens":1100,"cost":0.0042}}),
        ]) + "data: [DONE]\n\n"),
    )]);
    // Provider-reported cost wins over the profile's local rates.
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.turn("one", "· $0.0042");
    tui.send(b"\x04");
    tui.finish(0);
    assert_eq!(peer.finish().len(), 1);
    let path = session_path(tmp.path());
    let mut reopened = Pty::start(tmp.path(), &["--session", path.to_str().unwrap()]);
    reopened.until("· $0.0042");
    reopened.idle();
    reopened.send(b"\x04");
    reopened.finish(0);
}

#[test]
fn a_new_session_starts_where_lh_was_launched_and_a_resumed_one_where_it_was_left() {
    let tmp = support::tempdir();
    let sub = tmp.path().join("sub");
    fs::create_dir(&sub).unwrap();
    let peer = Peer::start(vec![
        chat(None, "alpha reply"),
        chat(None, "beta reply"),
        chat(Some("pwd"), "Checking."),
        chat(None, "delta reply"),
    ]);
    let dir = tmp.path().join("config/lh");
    fs::create_dir_all(&dir).unwrap();
    // No `cwd`: a new session starts where lh is launched.
    write(
        &dir.join("config.json"),
        json!({
            "profiles": {"fixture": {"endpoint": format!("{}/model", peer.url), "model": "fixture"}},
            "allow_http": true,
            "policy": "policy.json"
        }),
    );
    write(
        &dir.join("policy.json"),
        json!({"version":1,"fallback":"allow","fragments":[]}),
    );
    let sessions = tmp.path().join("state/lh/sessions");
    let find = |text: &str| {
        (fs::read_dir(&sessions).unwrap())
            .map(|entry| entry.unwrap().path())
            .find(|path| log(path).iter().any(|r| r["message"]["content"] == text))
            .unwrap()
    };
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.turn("alpha", "alpha reply");
    tui.send(b":cd ./sub\r");
    tui.until("cwd ~/sub");
    tui.send(b"\x04");
    tui.finish(0);
    let first = find("alpha");
    // A new session does not follow the `:cd` of another.
    let mut fresh = Pty::start(tmp.path(), &[]);
    fresh.until(&ready());
    fresh.turn("beta", "beta reply");
    fresh.send(b"\x04");
    fresh.finish(0);
    assert_eq!(session_cwd(&find("beta")), tmp.path().to_str().unwrap());
    // The session the `:cd` moved continues there.
    let mut resumed = Pty::start(tmp.path(), &["--session-id", &session_id(&first)]);
    resumed.until(&ready());
    resumed.turn("run it", "delta reply");
    resumed.send(b"\x04");
    resumed.finish(0);
    let call = (log(&first).into_iter())
        .find(|r| r["type"] == "policy")
        .unwrap();
    assert_eq!(call["cwd"], sub.to_str().unwrap());
    assert_eq!(peer.finish().len(), 4);
}

#[test]
fn the_profile_and_effort_used_last_return_on_the_next_start() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![
        chat(None, "alpha reply"),
        chat(None, "beta reply"),
        chat(None, "gamma reply"),
    ]);
    let dir = tmp.path().join("config/lh");
    fs::create_dir_all(&dir).unwrap();
    // No `default`: the last used profile applies, else the first by name.
    write(
        &dir.join("config.json"),
        json!({
            "profiles": {
                "first": {"endpoint": format!("{}/model", peer.url), "model": "fixture-first",
                          "reasoning_efforts": ["low", "high"]},
                "second": {"endpoint": format!("{}/model", peer.url), "model": "fixture-second",
                           "reasoning_efforts": ["low", "high"]}
            },
            "allow_http": true,
            "cwd": tmp.path(),
            "policy": "policy.json"
        }),
    );
    write(
        &dir.join("policy.json"),
        json!({"version":1,"fallback":"allow","fragments":[]}),
    );
    // Nothing remembered yet: the first profile sorts in.
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until("first");
    tui.turn("one", "alpha reply");
    tui.send(b":profile second\r");
    tui.until("profile second");
    tui.send(b":effort high\r");
    tui.until("effort high");
    tui.turn("two", "beta reply");
    tui.send(b"\x04");
    tui.finish(0);
    // The newest session's last settings are the memory.
    let sessions = fs::read_dir(tmp.path().join("state/lh/sessions")).unwrap();
    let last: Vec<Value> = sessions.map(|e| settings(&e.unwrap().path())).collect();
    assert!(
        last.iter()
            .any(|s| s["profile"] == "second" && s["effort"] == "high"),
        "{last:?}"
    );
    // The next start repeats both, with no flags.
    let mut again = Pty::start(tmp.path(), &[]);
    again.until("second high");
    again.turn("three", "gamma reply");
    again.send(b"\x04");
    again.finish(0);
    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    let body = |n: usize| String::from_utf8_lossy(&requests[n].body).into_owned();
    assert!(body(2).contains("fixture-second"), "{}", body(2));
    assert!(
        body(2).contains(r#""reasoning_effort":"high""#),
        "{}",
        body(2)
    );
    // A flag still wins over the memory.
    let mut flagged = Pty::start(tmp.path(), &["--profile", "first"]);
    flagged.until("first high");
    flagged.send(b"\x04");
    flagged.finish(0);
}

#[test]
fn a_default_and_a_flag_win_over_the_profile_used_last() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![chat(None, "alpha reply"), chat(None, "beta reply")]);
    let dir = tmp.path().join("config/lh");
    fs::create_dir_all(&dir).unwrap();
    let config = |default: Option<&str>, names: &[&str]| {
        let profile = |name| json!({"endpoint": format!("{}/model", peer.url), "model": format!("fixture-{name}")});
        let profiles: serde_json::Map<String, Value> = names
            .iter()
            .map(|name| (name.to_string(), profile(name)))
            .collect();
        let mut file = json!({
            "profiles": profiles,
            "allow_http": true,
            "cwd": tmp.path(),
            "policy": "policy.json"
        });
        if let Some(name) = default {
            file["default"] = json!(name);
        }
        write(&dir.join("config.json"), &file);
    };
    write(
        &dir.join("policy.json"),
        json!({"version":1,"fallback":"allow","fragments":[]}),
    );
    let both = ["first", "second"];
    config(Some("second"), &both);
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until("second");
    tui.turn("one", "alpha reply");
    tui.send(b"\x04");
    tui.finish(0);
    // The config's default wins over the profile used last.
    config(Some("first"), &both);
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until("first");
    tui.turn("two", "beta reply");
    tui.send(b"\x04");
    tui.finish(0);
    // A session that does not load is no memory: the one before it is.
    let sessions = fs::read_dir(tmp.path().join("state/lh/sessions")).unwrap();
    let newest = (sessions.map(|e| e.unwrap().path()))
        .find(|path| log(path).iter().any(|r| r["message"]["content"] == "two"))
        .unwrap();
    fs::write(newest.join("conversation.jsonl"), "not json\n").unwrap();
    config(None, &both);
    let mut remembered = Pty::start(tmp.path(), &[]);
    remembered.until("second");
    remembered.send(b"\x04");
    remembered.finish(0);
    // A memory naming a profile the file no longer has is ignored.
    config(None, &["first", "third"]);
    let mut gone = Pty::start(tmp.path(), &[]);
    gone.until("first");
    gone.send(b"\x04");
    gone.finish(0);
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    assert!(String::from_utf8_lossy(&requests[0].body).contains("fixture-second"));
    assert!(String::from_utf8_lossy(&requests[1].body).contains("fixture-first"));
}
