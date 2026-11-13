fn termios(file: &File) -> libc::termios {
    // SAFETY: tcgetattr initializes valid termios storage using the owned tty fd.
    unsafe {
        let mut result = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(file.as_raw_fd(), &mut result), 0);
        result
    }
}
pub(super) fn configure(root: &Path, endpoint: &str) {
    let dir = root.join("config/lh");
    fs::create_dir_all(&dir).unwrap();
    write(
        &dir.join("config.yaml"),
        lh_testkit::config(
            json!({"version":1,"endpoint":endpoint,"model":"fixture","allow_http":true,
                   // Commands run through the POSIX shell, as in agent.rs:
                   // only a test that says so needs bash.
                   "shell":lh_testkit::sh(),
                   "policy":{"shell":{(ALLOW):"allow"}},
                   // The status line measures against the threshold, not the
                   // window: 1.1k of 8k here, a reply this fixture never
                   // reaches, so no compaction runs; the compaction tests set
                   // their own.
                   "context_tokens":10000,"compact_threshold":8000,
                   "cost":{"input_usd_per_million":1.0,"output_usd_per_million":2.0},
                   "colors":{"background":"#000000"}}),
        ),
    );
}
/// A rule for the commands these tests send: a plain command with plain
/// arguments, or one `sh -c` script in quotes.
const ALLOW: &str = r"(mkdir|touch|printf|cat|sleep|pwd|true)( [^;&|<>$`()\n]*)?|sh -c '[^']*'";
fn rules(root: &Path, policy: Value) {
    let (path, mut config) = config_file(root);
    config["policy"] = policy;
    write(&path, config);
}
pub(super) fn chat(command: Option<&str>, text: &str) -> Vec<u8> {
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

/// A pipe a command waits on: `cat gate`, run in `dir`, blocks until stopped.
fn gate(dir: &Path) {
    let path = std::ffi::CString::new(dir.join("gate").as_os_str().as_bytes()).unwrap();
    // SAFETY: a valid C string and a plain mode.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

fn batch(commands: &[(&str, &str)]) -> Vec<u8> {
    let calls: Vec<_> = commands.iter().enumerate().map(|(index, (id, command))| {
        json!({"index":index,"id":id,"type":"function","function":{"name":"shell","arguments":json!({"command":command,"timeout":2}).to_string()}})
    }).collect();
    response(
        &(events(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]}),
        ]) + "data: [DONE]\n\n"),
    )
}
pub(super) fn session_path(root: &Path) -> PathBuf {
    let mut sessions = fs::read_dir(root.join("state/lh/sessions")).unwrap();
    sessions.next().unwrap().unwrap().path()
}
fn log(path: &Path) -> Vec<Value> {
    lh_testkit::records(&path.join("conversation.jsonl"))
}
fn statuses(records: &[Value]) -> Vec<(Option<&str>, Option<&str>)> {
    (records.iter().map(|v| &v["message"]["result"]))
        .filter(|r| r.is_object())
        .map(|r| (r["status"].as_str(), r["reason"].as_str()))
        .collect()
}
fn settings(path: &Path) -> Value {
    let log = log(path);
    log.into_iter()
        .rev()
        .find(|record| record["type"] == "settings")
        .unwrap()
}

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
const SPINNER: [char; 7] = ['⢄', '⢂', '⢁', '⡁', '⡈', '⡐', '⡠'];
const PHASES: [&str; 10] = [
    "queued",
    "requested",
    "thinking",
    "generating",
    "tool",
    "agents",
    "approval",
    "retrying",
    "compacting",
    "stopping",
];
/// The rule cells before a phase, and the space that sets the phase off from
/// them: no rule row without one has that space.
const RULE: &str = "─── ";
fn phase(row: &str) -> bool {
    row.starts_with(RULE) && PHASES.iter().any(|word| row.contains(word))
}

/// A row that says this view's turn runs: the phase, or a call waiting for
/// its result. A running child has a row of its own instead, with the agent
/// spinner and the word for what it does, and a picker's flag marks a running
/// session.
fn running(row: &str) -> bool {
    let call = SPINNER.iter().any(|spin| row.starts_with(*spin));
    row.starts_with(RULE) || (call && !row.contains(" · agents · "))
}
/// The program and its version, taken from the crate so the tests follow the
/// one value the startup line, the window title, and `--version` share.
const NAME: &str = lh_host::NAME;
/// A fresh TUI is ready once the banner that opens it is out: the program's
/// name and version, on its own or beside the big logo.
pub(super) fn ready() -> String {
    format!("{} v{}", lh_host::TITLE, lh_host::VERSION)
}

#[test]
#[ignore = "gap: G17 terminal approval/cancel/stream scenarios use old screen facts; not mechanical PTY ports"]
fn approval_is_explicit_once_only_and_deny_continues_without_changing_config() {
    let tmp = lh_testkit::tempdir();
    let calls = [
        ("one", "mkdir once"),
        ("two", "mkdir once"),
        ("three", "touch never"),
    ];
    let peer = Peer::start(vec![batch(&calls), chat(None, "approval completed")]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    rules(tmp.path(), json!({}));
    let config = tmp.path().join("config/lh/config.yaml");
    let original_config = fs::read(&config).unwrap();
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b"request\r");
    let approval = "\x1b]777;notify;lh;approval waiting (";
    tui.until("? mkdir once");
    tui.until("timeout 2s");
    tui.until("y runs it once");
    // The notification rings once the question shown is answerable.
    tui.until(approval);
    let path = session_path(tmp.path());
    assert!(!path.join("tool-0.bin").exists());
    assert!(!log(&path).iter().any(|v| v["type"] == "policy"));
    // A fresh key answers the flushed question, without advancing any clock.
    // Pretyped batches and paste never acquire consent.
    tui.send(b"y");
    // Every call of the batch is asked about before any runs. Queued calls
    // already show `$ mkdir once` beside the first question. Only a new
    // notification distinguishes the second identical approval from redraws
    // of the first, whose unchanged row the frame does not write again.
    tui.until(approval);
    assert!(tui.shown().contains("? mkdir once"), "{}", tui.shown());
    assert!(!tmp.path().join("once").exists());
    assert!(!log(&path).iter().any(|v| v["type"] == "policy"));
    tui.send(b"n");
    tui.until("? touch never");
    tui.until(approval);
    tui.send(b"n");
    tui.until("approval completed");
    tui.idle();
    tui.click_row(" ▸ 3 calls");
    tui.until("$ mkdir once  not run: the user declined");
    tui.quit();
    assert!(tmp.path().join("once").is_dir());
    assert!(path.join("tool-0.bin").is_file());
    assert!(!path.join("tool-1.bin").exists());
    assert!(!tmp.path().join("never").exists());
    assert_eq!(fs::read(&config).unwrap(), original_config);
    let records = log(&path);
    let policies: Vec<_> = records.iter().filter(|v| v["type"] == "policy").collect();
    assert_eq!(policies.len(), 3);
    assert_eq!(policies[0]["decision"], "ask");
    assert_eq!(policies[0]["approval"], "allow_once");
    assert!(policies[1..].iter().all(|v| v["approval"] == "deny"));
    let no = (Some("skipped"), Some("declined"));
    assert_eq!(statuses(&records), [(Some("exited"), None), no, no]);
    let original = fs::read(path.join("conversation.jsonl")).unwrap();
    let mut reopened = Pty::start(tmp.path(), &["--session", path.to_str().unwrap()]);
    reopened.until(&ready());
    reopened.until("approval completed");
    reopened.idle();
    // History is not a live permission request.
    assert!(!reopened.output.contains("y runs it once"));
    reopened.quit();
    assert_eq!(fs::read(path.join("conversation.jsonl")).unwrap(), original);
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    let body = String::from_utf8_lossy(&requests[1].body);
    assert!(body.contains("not run: the user declined"));
    // An approved call looks like any other to the model.
    assert!(!body.contains("approv"), "{body}");
}

#[test]
#[ignore = "gap: G17 terminal approval/cancel/stream scenarios use old screen facts; not mechanical PTY ports"]
fn explicit_cancel_closes_approval_batch_but_view_loss_requires_reattach_and_cancel() {
    for action in ["ctrl-c", "esc", "exit", "terminate", "hangup"] {
        let tmp = lh_testkit::tempdir();
        let calls = [("one", "touch never"), ("two", "touch later")];
        let peer = Peer::start(vec![batch(&calls)]);
        configure(tmp.path(), &format!("{}/model", peer.url));
        rules(tmp.path(), json!({}));
        let mut tui = Pty::start(tmp.path(), &[]);
        tui.until(&ready());
        tui.send(b"request\r");
        tui.until("y runs it once");
        let path = session_path(tmp.path());
        match action {
            "ctrl-c" | "esc" => {
                // Cancelling an approval needs no consent: Ctrl-C once, or
                // Esc as its default chain says, twice.
                let keys: &[u8] = if action == "esc" {
                    b"\x1b\x1b"
                } else {
                    b"\x03"
                };
                tui.send(keys);
                tui.until("cancelled · ");
                tui.idle();
                tui.quit();
            }
            "exit" => {
                tui.quit();
            }
            _ => {
                // A hangup is a closed terminal or a killed tmux pane.
                let hangup = action == "hangup";
                let signal = if hangup { libc::SIGHUP } else { libc::SIGTERM };
                // SAFETY: the test owns this exact unreaped child PID.
                let result = unsafe { libc::kill(tui.child.id() as i32, signal) };
                assert_eq!(result, 0);
                tui.finish(130);
            }
        }
        if matches!(action, "exit" | "terminate" | "hangup") {
            // Losing the view is neither cancellation nor permission. The
            // accepted turn must still expose the same first approval to a
            // new real view, without policies/results fabricated on exit.
            // It neither ended the work, answered an approval nor closed
            // the batch.
            let waiting = log(&path);
            let kinds: Vec<_> = waiting.iter().map(|record| &record["type"]).collect();
            assert!(
                !kinds
                    .iter()
                    .any(|kind| *kind == "done" || *kind == "policy"),
                "{action}"
            );
            assert!(statuses(&waiting).is_empty(), "{action}");
            assert!(path.is_absolute());
            let mut reattached = Pty::start(tmp.path(), &["--session", path.to_str().unwrap()]);
            reattached.until(&ready());
            reattached.until("? touch never");
            reattached.until("y runs it once");
            assert!(!tmp.path().join("never").exists() && !tmp.path().join("later").exists());
            reattached.send(b"\x03");
            reattached.until("cancelled · ");
            reattached.idle();
            reattached.quit();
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
#[ignore = "gap: G17 terminal approval/cancel/stream scenarios use old screen facts; not mechanical PTY ports"]
fn reply_text_arrives_while_the_turn_runs_not_after_it() {
    let tmp = lh_testkit::tempdir();
    // The provider stops after its first delta until the test has seen it on
    // the screen: a reply that only arrives whole never shows the first half
    // with the turn still running.
    let (release, waiting) = std::sync::mpsc::channel();
    let (go, wait) = std::sync::mpsc::channel();
    let gate = std::sync::Arc::new(std::sync::Mutex::new(wait));
    let first =
        events(&[json!({"choices":[{"index":0,"delta":{"content":"first half of the answer"}}]})]);
    let rest = events(&[
        json!({"choices":[{"index":0,"delta":{"content":" and the second half"},"finish_reason":"stop"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":100}}),
    ]) + "data: [DONE]\n\n";
    let body = format!("{first}{rest}");
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let peer = Peer::serve(1, move |_, stream| {
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(first.as_bytes()).unwrap();
        stream.flush().unwrap();
        let _ = release.send(());
        gate.lock().unwrap().recv_timeout(HANG).unwrap();
        stream.write_all(rest.as_bytes()).unwrap();
        stream.flush().unwrap();
    });
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b"what is it\r");
    tui.until("first half of the answer");
    tui.until_running();
    assert!(
        !tui.shown().contains("and the second half"),
        "the reply was still streaming: {}",
        tui.shown()
    );
    waiting.recv_timeout(HANG).unwrap();
    go.send(()).unwrap();
    tui.until("and the second half");
    tui.idle();
    tui.quit();
}

#[test]
#[ignore = "gap: G15 terminal loss exits on the next key rather than retaining a reconnectable old view"]
fn a_lost_runtime_keeps_the_draft_and_a_new_one_follows() {
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(vec![chat(None, "answered by the new runtime")]);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    // The first frame does not wait for the runtime; the view connects next.
    assert!(lh_testkit::until(
        || lh_testkit::runtime_socket(tmp.path()).is_some()
    ));
    let socket = lh_testkit::runtime_socket(tmp.path()).expect("the view's runtime");
    let lost = lh_host::socket::runtime_pid(&socket).expect("its process");
    tui.send(b"the kept draft");
    tui.until("the kept draft");
    crate::command::stop_runtime(&socket, libc::SIGKILL);
    tui.until("runtime reconnected");
    let found = lh_testkit::runtime_socket(tmp.path())
        .and_then(|socket| lh_host::socket::runtime_pid(&socket));
    assert!(
        found.is_some_and(|pid| pid != lost),
        "a new runtime serves the view"
    );
    assert!(tui.shown().contains("the kept draft"), "{}", tui.shown());
    tui.send(b"\r");
    tui.until("answered by the new runtime");
    tui.idle();
    tui.quit();
    assert_eq!(peer.finish().len(), 1);
}

pub(super) fn config_file(root: &Path) -> (PathBuf, Value) {
    let path = root.join("config/lh/config.yaml");
    let config = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    (path, config)
}

fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
#[ignore = "gap: G16 terminal row-layout/repaint budget and session-list integration need new PTY assertions"]
fn no_color_leaves_every_row_in_the_terminal_colors() {
    let tmp = lh_testkit::tempdir();
    configure(tmp.path(), "http://127.0.0.1:1/model");
    let mut tui = Pty::with_env(tmp.path(), &["--name", "parser"], &[("NO_COLOR", "1")]);
    tui.until(&ready());
    // The banner opens the transcript, so its row can follow the ready rows.
    assert!(
        lh_testkit::until(|| tui.shown().contains("parser")),
        "the banner shows the name: {:?}",
        tui.shown()
    );
    assert!(
        !tui.output.contains("\x1b[38;5;") && !tui.output.contains("\x1b[48;"),
        "{:?}",
        tui.output
    );
    tui.quit();
}

#[test]
#[ignore = "gap: G16 terminal row-layout/repaint budget and session-list integration need new PTY assertions"]
fn the_banner_the_title_and_the_badge_show_the_session() {
    let tmp = lh_testkit::tempdir();
    // Nothing is sent, so no request reaches this endpoint.
    configure(tmp.path(), "http://127.0.0.1:1/model");
    let mut tui = Pty::with_env(
        tmp.path(),
        &["--name", "parser"],
        &[("COLORTERM", "truecolor")],
    );
    tui.until("session parser \u{b7} ");
    // The banner is a blank row, then the screen's next three rows: the logo
    // and the program and version, then the session with its id, eight
    // characters, then the shell, inset two cells from each side.
    let shown = tui.shown();
    let rows: Vec<&str> = shown.lines().collect();
    assert_eq!(rows.first().copied(), Some(""), "{shown:?}");
    let banner = rows.get(1).copied().unwrap_or_default();
    assert!(
        banner.ends_with("lever harness v0.0.0"),
        "the program and version open it: {banner:?}"
    );
    assert!(banner.starts_with("  "), "the logo is inset: {banner:?}");
    let session = rows.get(2).copied().unwrap_or_default();
    let id = session.rsplit_once(" \u{b7} ").unwrap().1;
    assert_eq!(id.len(), 8, "{session:?}");
    assert!(
        rows.get(3)
            .is_some_and(|row| row.contains("  shell env -C ")),
        "the shell is the third row: {shown:?}"
    );
    // The name is in the title, which the frame writes before its rows, and
    // on the badge: the row's background sets its text, and the accent the
    // badge.
    assert!(
        tui.output.contains(&format!("\x1b]2;{NAME} · parser\x07")),
        "the title names the session"
    );
    let shown = tui.shown();
    assert!(shown.contains(" parser "), "{shown}");
    // Over a row with its own background, the accent is the badge's
    // background and the row's is its text. The accent is one of the pool's
    // bright colors, picked by the session's own id.
    let accent = (9..=14).find(|index| tui.output.contains(&format!("48;5;{index}")));
    assert!(
        accent.is_some(),
        "the badge carries an accent of the pool as its background"
    );
    tui.send(b"a draft");
    tui.until("a draft");
    tui.send(&[8; 7]);
    tui.idle();
    assert!(!tui.output.contains("enter sends"));
    tui.send(b"/name\r");
    tui.until(&format!("\x1b]2;{NAME}\x07"));
    tui.quit();
}

/// H2: every drawing interval is synchronized, with cursor hiding and
/// autowrap suppression inside it. One 100-key input batch makes at most two
/// frames; a resized/lent screen still forces a fresh full frame.
#[test]
#[ignore = "gap: G16 terminal row-layout/repaint budget and session-list integration need new PTY assertions"]
fn synchronized_frames_batch_keys_and_keep_terminal_modes_balanced() {
    let tmp = lh_testkit::tempdir();
    configure(tmp.path(), "http://127.0.0.1:1/model");
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.idle();
    let before = tui.output.len();
    tui.send(&[b'x'; 100]);
    tui.until(&"x".repeat(100));
    tui.idle();
    let frames = synchronized_frames(&tui.output[before..]);
    assert!((1..=2).contains(&frames.len()), "{} frames", frames.len());
    for frame in frames {
        frame_cell_writing_rows(frame);
    }
    let alternate = tui.output.find("\x1b[?1049h").unwrap();
    let kitty = tui.output.find("\x1b[>1u").unwrap();
    assert!(alternate < kitty);
    tui.send(b"\x15");
    tui.quit();
}

/// H2's real spinner frame, not a hand-built Canvas. Hold the provider at its
/// existing request gate so no reply mutates the document. Advance only the
/// shared test clock and use the existing bounded text/closing-frame barriers.
#[test]
#[ignore = "gap: G16 terminal row-layout/repaint budget and session-list integration need new PTY assertions"]
fn a_complete_spinner_tick_writes_at_most_three_cell_rows() {
    let tmp = lh_testkit::tempdir();
    let provider = shared::Provider::start(vec![chat(None, "finished")]);
    configure(tmp.path(), &provider.url());
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    tui.send(b"spinner frame\r");
    provider.arrived(0, &mut [&mut tui]);
    tui.until("⢄ requested 0s");
    tui.until("\x1b[?2026l");
    for spinner in ['⢂', '⢁', '⡁'] {
        let before = tui.output.len();
        lh_testkit::advance(tmp.path(), Duration::from_millis(80));
        let label = format!("{spinner} requested 0s");
        tui.until(&label);
        tui.until("\x1b[?2026l");
        let frames = synchronized_frames(&tui.output[before..]);
        let frame = frames
            .into_iter()
            .find(|frame| find(frame, &label).is_some())
            .unwrap();
        let rows = frame_cell_writing_rows(frame);
        assert!((1..=3).contains(&rows), "{rows} rows: {frame:?}");
    }
    provider.reply();
    tui.until("finished");
    tui.idle();
    tui.quit();
    assert_eq!(provider.finish().len(), 1);
}

#[test]
#[ignore = "gap: G16 terminal row-layout/repaint budget and session-list integration need new PTY assertions"]
fn paging_up_shows_older_rows_and_keeps_the_input_live() {
    let tmp = lh_testkit::tempdir();
    let reply = |n| chat(None, &format!("reply {n}\n\none\n\ntwo\n\nthree"));
    let replies = (0..3).map(reply).collect();
    let peer = Peer::start(replies);
    configure(tmp.path(), &format!("{}/model", peer.url));
    let mut tui = Pty::start(tmp.path(), &[]);
    tui.until(&ready());
    // Three turns, each read to its own end: the stats row is a race of its
    // own, and this test is about the rows above the input.
    for n in 0..3 {
        tui.send(format!("prompt {n}\r").as_bytes());
        tui.until(&format!("reply {n}"));
        // The view learns the turn ended from its next poll, and only then
        // takes another prompt.
        tui.idle();
    }
    assert!(!tui.shown().contains("reply 0"));
    tui.send(b"\x1b[5~");
    tui.send(b"\x1b[5~");
    tui.until("reply 0");
    assert!(tui.shown().contains("three"), "{:?}", tui.shown());
    tui.send(b"typing");
    tui.until("typing");
    let shown = tui.shown();
    assert!(shown.contains("↓ latest message · ctrl+down"), "{shown:?}");
    tui.send(b"\x1b[1;5B");
    tui.absent("reply 0");
    tui.send(b"\x03");
    tui.quit();
    peer.finish();
}

/// `/shell` sets the shell this session's commands run through: before the
/// first turn the header records it; after, a settings record does. A
/// `/profile` keeps it.
#[test]
#[ignore = "gap: G17 terminal approval/cancel/stream scenarios use old screen facts; not mechanical PTY ports"]
fn failures_before_the_screen_is_taken_leave_the_terminal_alone() {
    let tmp = lh_testkit::tempdir();
    let output = crate::lh(tmp.path()).output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("TuiRequiresTerminal"));
    // No config, then an unknown session id: neither touches the network,
    // the sessions, or the terminal.
    for (args, error) in [
        (&[][..], "MissingConfiguration"),
        (&["--session", "missing"][..], "UnknownSession"),
    ] {
        let mut tui = Pty::start(tmp.path(), args);
        tui.until(error);
        assert_eq!(tui.wait_code(), 1);
        assert!(!tui.output.contains("\x1b[?2004h"));
        assert!(!tmp.path().join("state").exists());
        configure(tmp.path(), "http://127.0.0.1:1/model");
    }
}

#[cfg(test)]
mod grid {
    use super::*;

    /// A row written twice is new the second time: `until` reads from the
    /// byte its last match ended at, so a note drawn again is not the one
    /// already seen.
    #[test]
    fn a_note_written_twice_is_matched_twice() {
        let mut screen = Screen::default();
        screen.feed(b"note\r\n", 0);
        assert_eq!(screen.text_since(0), "note");
        // The match ended after the row's last cell: the row it saw is old.
        assert_eq!(screen.text_since(4), "");
        screen.feed(b"note\r\n", 6);
        assert_eq!(screen.text_since(4), "note", "the row written again is new");
        // A frame's rows are new together, and a row an earlier match saw is
        // not new again.
        let mut frame = Screen::default();
        frame.feed(b"\x1b[1;1Hone\x1b[2;1Htwo", 0);
        assert_eq!(frame.text_since(0), "one\ntwo");
        assert_eq!(frame.text_since(frame.written[0]), "two");
    }
}
