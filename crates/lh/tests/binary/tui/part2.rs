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

pub(super) fn session_path(root: &Path) -> PathBuf {
    let mut sessions = fs::read_dir(root.join("state/lh/sessions")).unwrap();
    sessions.next().unwrap().unwrap().path()
}
fn log(path: &Path) -> Vec<Value> {
    lh_testkit::records(&path.join("conversation.jsonl"))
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
/// A fresh TUI is ready once the banner that opens it is out: the program's
/// name and version, on its own or beside the big logo.
pub(super) fn ready() -> String {
    format!("{} v{}", lh_host::TITLE, lh_host::VERSION)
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

pub(super) fn config_file(root: &Path) -> (PathBuf, Value) {
    let path = root.join("config/lh/config.yaml");
    let config = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    (path, config)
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
