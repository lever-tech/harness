//! Independent views of the public CLI must share execution, not just history.
use super::*;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    fs::OpenOptions,
    net::TcpStream,
    os::unix::{
        fs::OpenOptionsExt,
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    sync::mpsc::{self, Receiver},
    thread,
    time::Instant,
};

pub(super) fn shell_available() -> bool {
    if Path::new("/bin/sh").is_file() {
        true
    } else {
        eprintln!("skipping shared-session shell fixture: /bin/sh is missing");
        false
    }
}

/// Each socket gate is reached only after the complete request was read.
/// The peer keeps accepting while the test holds replies, so independent
/// sessions can reach the provider concurrently. Drop closes every held socket
/// to release accepted work on panic, rather than orphaning a blocked runtime.
pub(super) struct Provider {
    peer: Option<Peer>,
    reached: Receiver<(usize, TcpStream)>,
    held: RefCell<BTreeMap<usize, TcpStream>>,
    current: Cell<Option<usize>>,
    replies: Vec<Vec<u8>>,
}
impl Provider {
    pub(super) fn start(replies: Vec<Vec<u8>>) -> Self {
        let (arrived, reached) = mpsc::channel();
        let count = replies.len();
        // Keep one extra slot to capture an unwanted duplicate request too.
        let peer = Peer::serve(count + 1, move |index, stream| {
            if index < count {
                let _ = arrived.send((index, stream.try_clone().unwrap()));
            } else {
                let _ = stream.write_all(&chat(None, "unexpected duplicate request"));
            }
        });
        Self {
            peer: Some(peer),
            reached,
            held: RefCell::new(BTreeMap::new()),
            current: Cell::new(None),
            replies,
        }
    }
    pub(super) fn url(&self) -> String {
        format!("{}/model", self.peer.as_ref().unwrap().url)
    }
    /// Drain every active terminal while waiting: redraw output can otherwise
    /// fill its PTY before the UI reads Enter and starts the provider request.
    /// Reading leaves each terminal's match position unchanged.
    pub(super) fn arrived(&self, expected: usize, views: &mut [&mut Pty]) {
        let started = Instant::now();
        let mut reached = Err(mpsc::TryRecvError::Empty);
        lh_testkit::until(|| {
            for view in views.iter_mut() {
                view.read();
            }
            reached = self.reached.try_recv();
            !matches!(reached, Err(mpsc::TryRecvError::Empty))
        });
        let (index, stream) = match reached {
            Ok(request) => request,
            Err(error) => {
                let problem = match error {
                    mpsc::TryRecvError::Empty => "timed out",
                    mpsc::TryRecvError::Disconnected => "peer disconnected",
                };
                let output: Vec<_> = views
                    .iter()
                    .map(|view| {
                        let tail = view
                            .output
                            .char_indices()
                            .rev()
                            .nth(2047)
                            .map_or(0, |(index, _)| index);
                        (view.child.id(), view.output.len(), &view.output[tail..])
                    })
                    .collect();
                panic!(
                    "provider {} waiting for request {expected}: {problem} after {:?}; \
                 last arrival {:?}; PTYs (pid, output bytes, last 2048 chars): {output:?}",
                    self.url(),
                    started.elapsed(),
                    self.current.get()
                );
            }
        };
        assert_eq!(index, expected, "out-of-order request at {}", self.url());
        assert!(self.held.borrow_mut().insert(index, stream).is_none());
        self.current.set(Some(index));
    }
    pub(super) fn reply(&self) {
        self.reply_to(self.current.get().unwrap());
    }
    fn reply_to(&self, index: usize) {
        self.held
            .borrow_mut()
            .remove(&index)
            .unwrap()
            .write_all(&self.replies[index])
            .unwrap();
    }
    /// Start a deliberately incomplete SSE response. Observing this text is a
    /// positive liveness barrier; explicit cancellation must close the socket.
    pub(super) fn stream_text(&self, index: usize, text: &str) {
        let piece = events(&[json!({"choices":[{"index":0,
            "delta":{"content":text},"finish_reason":null}]})]);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
             Content-Length: 100000\r\nConnection: close\r\n\r\n{piece}"
        );
        self.held
            .borrow_mut()
            .get_mut(&index)
            .unwrap()
            .write_all(response.as_bytes())
            .unwrap();
    }
    pub(super) fn expect_closed(&self) {
        let mut stream = self
            .held
            .borrow_mut()
            .remove(&self.current.get().unwrap())
            .unwrap();
        lh_testkit::until_closed(&mut stream, || {});
    }
    pub(super) fn finish(mut self) -> Vec<lh_testkit::Captured> {
        self.held.get_mut().clear();
        self.peer.take().unwrap().stop()
    }
}
impl Drop for Provider {
    fn drop(&mut self) {
        self.held.get_mut().clear();
        self.peer.take();
    }
}

/// The shipped editor uses only /bin/sh builtins. Its pipe is held open by the
/// fixture, so releasing it never blocks, including during panic cleanup.
struct EditorView {
    tui: Pty,
    release: File,
    root: PathBuf,
    lent: bool,
}
impl EditorView {
    fn start(root: &Path) -> Self {
        gate(root);
        let release = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(root.join("gate"))
            .unwrap();
        fs::write(
            root.join("editor.sh"),
            "printf entered > \"$HOME/editor-entered\"\n\
             IFS= read -r answer < \"$HOME/gate\"\n\
             printf 'shared editor draft\\n' > \"$1\"\n\
             printf done > \"$HOME/editor-done\"\n",
        )
        .unwrap();
        Self {
            tui: Pty::with_env(root, &[], &[("PATH", "/bin:/usr/bin")]),
            release,
            root: root.into(),
            lent: false,
        }
    }
    fn lend(&mut self) {
        self.lent = true;
        self.tui.send(b"\x07");
        assert!(
            lh_testkit::until(|| {
                self.tui.read();
                self.root.join("editor-entered").is_file()
            }),
            "the blocking editor never took the terminal; PTY pid {}, output tail {:?}",
            self.tui.child.id(),
            &self.tui.output[self
                .tui
                .output
                .char_indices()
                .rev()
                .nth(2047)
                .map_or(0, |(at, _)| at)..]
        );
    }
    fn resume(&mut self) {
        self.release.write_all(b"resume\n").unwrap();
        assert!(lh_testkit::until(|| {
            self.tui.read();
            self.root.join("editor-done").is_file()
        }));
        self.lent = false;
        self.tui.until("shared editor draft");
    }
}
impl Drop for EditorView {
    fn drop(&mut self) {
        if self.lent {
            let _ = self.release.write_all(b"cleanup\n");
            // Keep the pipe and view alive until the editor can consume the
            // release. The PTY's own Drop then reaps the view, not an orphaned
            // shell still waiting on its pipe.
            let _ = lh_testkit::until(|| {
                self.tui.read();
                self.root.join("editor-done").is_file()
                    || matches!(self.tui.child.try_wait(), Ok(Some(_)))
            });
        }
    }
}

fn messages(request: &lh_testkit::Captured) -> Vec<Value> {
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    body["messages"].as_array().unwrap().clone()
}
fn users(records: &[Value]) -> Vec<&str> {
    records
        .iter()
        .filter(|record| record["message"]["role"] == "user")
        .map(|record| record["message"]["content"].as_str().unwrap())
        .collect()
}
fn completed(records: &[Value], turns: usize) {
    assert_eq!(
        records.iter().filter(|r| r["type"] == "started").count(),
        turns
    );
    let done: Vec<_> = records.iter().filter(|r| r["type"] == "done").collect();
    assert_eq!(done.len(), turns);
    assert!(
        done.iter()
            .all(|r| r["outcome"] == "completed" && r["error"].is_null())
    );
}

#[test]
fn another_view_answers_while_the_owner_is_in_an_editor_without_stale_approval() {
    if !shell_available() {
        return;
    }
    let tmp = lh_testkit::tempdir();
    let command = "printf x >> shared-approved";
    let provider = Provider::start(vec![
        batch(&[("first", command)]),
        batch(&[("second", command)]),
        chat(None, "shared approvals finished"),
    ]);
    configure(tmp.path(), &provider.url());
    rules(tmp.path(), json!({}));
    let mut a = EditorView::start(tmp.path());
    a.tui.until(&ready());
    a.tui.send(b"approval from A\r");
    provider.arrived(0, &mut [&mut a.tui]);
    a.tui.until_running();
    let session = session_path(tmp.path());
    let mut b = Pty::start(tmp.path(), &["--session", session.to_str().unwrap()]);
    b.until_running();
    a.lend();
    provider.reply();
    let approval = "\x1b]777;notify;lh;approval waiting (";
    b.until(approval);
    b.until("? printf x >> shared-approved");
    lh_testkit::advance(tmp.path(), Duration::from_secs(1));
    b.send(b"y");
    provider.arrived(1, &mut [&mut a.tui, &mut b]);
    assert!(!tmp.path().join("editor-done").exists());
    assert_eq!(fs::read(tmp.path().join("shared-approved")).unwrap(), b"x");

    // The first call is resolved while A is away. Back at A, y must be plain
    // draft text, not an answer to its old permission request.
    a.resume();
    // A must have left its approval screen first: a key sent early answers
    // the question it still shows, and the draft would never appear.
    a.tui.absent("y runs it once");
    a.tui.send(b"\x15y-draft");
    a.tui.until("y-draft");
    let frame = a.tui.output.rsplit("\x1b(B").next().unwrap();
    assert!(
        !frame.contains("y runs it once"),
        "stale approval: {frame:?}"
    );
    a.tui.send(b"\x15");
    provider.reply();
    b.until(approval);
    b.until("? printf x >> shared-approved");
    assert_eq!(fs::read(tmp.path().join("shared-approved")).unwrap(), b"x");
    assert!(!session.join("tool-1.bin").exists());
    lh_testkit::advance(tmp.path(), Duration::from_secs(1));
    b.send(b"n");
    provider.arrived(2, &mut [&mut a.tui, &mut b]);
    provider.reply();
    a.tui.until("shared approvals finished");
    b.until("shared approvals finished");
    a.tui.idle();
    b.idle();
    a.tui.quit();
    b.quit();

    assert_eq!(fs::read(tmp.path().join("shared-approved")).unwrap(), b"x");
    let records = log(&session);
    completed(&records, 1);
    assert_eq!(users(&records), ["approval from A"]);
    let policies: Vec<_> = records.iter().filter(|r| r["type"] == "policy").collect();
    assert_eq!(policies.len(), 2);
    assert_eq!(policies[0]["approval"], "allow_once");
    assert_eq!(policies[1]["approval"], "deny");
    assert_eq!(
        statuses(&records),
        [(Some("exited"), None), (Some("skipped"), Some("declined"))]
    );
    let requests = provider.finish();
    assert_eq!(requests.len(), 3);
    assert!(messages(&requests[1]).iter().any(|m| m["role"] == "tool"));
    assert!(messages(&requests[2]).iter().any(|m| {
        m["role"] == "tool" && m["content"].as_str().unwrap().contains("the user declined")
    }));
}

#[test]
fn another_view_queues_multiline_input_once_in_the_running_turn() {
    if !shell_available() {
        return;
    }
    let tmp = lh_testkit::tempdir();
    let provider = Provider::start(vec![
        chat(None, "first shared response"),
        chat(None, "queued shared response"),
    ]);
    configure(tmp.path(), &provider.url());
    let mut a = Pty::start(tmp.path(), &[]);
    a.until(&ready());
    a.send(b"initial shared prompt\r");
    provider.arrived(0, &mut [&mut a]);
    let session = session_path(tmp.path());
    let mut b = Pty::start(tmp.path(), &["--session", session.to_str().unwrap()]);
    b.until_running();
    let queued = "queued from B\nsecond line kept exactly";
    b.send(format!("\x1b[200~{queued}\x1b[201~\r").as_bytes());
    // The pending-row marker acknowledges submission, unlike the draft echo.
    b.until("» queued from B …");
    assert_eq!(users(&log(&session)), ["initial shared prompt"]);
    provider.reply();
    provider.arrived(1, &mut [&mut a, &mut b]);
    provider.reply();
    a.until("queued shared response");
    b.until("queued shared response");
    a.idle();
    b.idle();
    a.quit();
    b.quit();

    let records = log(&session);
    completed(&records, 1);
    assert_eq!(users(&records), ["initial shared prompt", queued]);
    let requests = provider.finish();
    assert_eq!(requests.len(), 2, "a view started duplicate inference");
    let sent: Vec<_> = messages(&requests[1])
        .into_iter()
        .filter(|m| m["role"] == "user")
        .map(|m| m["content"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(sent, ["initial shared prompt", queued]);
}

#[test]
fn accepted_work_finishes_with_no_views_and_a_new_view_reads_the_result() {
    if !shell_available() {
        return;
    }
    let tmp = lh_testkit::tempdir();
    let provider = Provider::start(vec![chat(None, "finished without any views")]);
    configure(tmp.path(), &provider.url());
    let mut a = Pty::start(tmp.path(), &[]);
    a.until(&ready());
    a.send(b"finish after I disconnect\r");
    provider.arrived(0, &mut [&mut a]);
    let session = session_path(tmp.path());
    // Do not attach B until the accepted request has completed with no views.
    a.quit();
    provider.reply();
    assert!(
        lh_testkit::until(|| {
            fs::read_to_string(session.join("conversation.jsonl"))
                .unwrap()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|r| r["type"] == "done" && r["outcome"] == "completed")
        }),
        "accepted work did not finish after its last view disconnected"
    );
    let mut b = Pty::start(tmp.path(), &["--session", session.to_str().unwrap()]);
    b.until("finished without any views");
    b.idle();
    b.quit();
    let records = log(&session);
    completed(&records, 1);
    assert_eq!(users(&records), ["finish after I disconnect"]);
    assert!(records.iter().any(|r| {
        r["message"]["role"] == "assistant"
            && r["message"]["content"] == "finished without any views"
    }));
    assert_eq!(provider.finish().len(), 1);
}

#[test]
fn another_view_explicitly_cancels_the_same_provider_request() {
    if !shell_available() {
        return;
    }
    let tmp = lh_testkit::tempdir();
    let provider = Provider::start(vec![chat(None, "must not complete")]);
    configure(tmp.path(), &provider.url());
    let mut a = Pty::start(tmp.path(), &[]);
    a.until(&ready());
    a.send(b"cancel this exact request\r");
    provider.arrived(0, &mut [&mut a]);
    a.until_running();
    let session = session_path(tmp.path());
    let mut b = Pty::start(tmp.path(), &["--session", session.to_str().unwrap()]);
    b.until_running();
    b.send(b"\x03");
    a.until_while("cancelled · ", || b.read());
    b.until("cancelled · ");
    a.idle();
    b.idle();
    // Also prove that cancellation closed the original provider connection;
    // neither a local status change nor detaching B is sufficient.
    provider.expect_closed();
    a.quit();
    b.quit();
    let records = log(&session);
    assert_eq!(users(&records), ["cancel this exact request"]);
    assert_eq!(records.iter().filter(|r| r["type"] == "started").count(), 1);
    let done: Vec<_> = records.iter().filter(|r| r["type"] == "done").collect();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["error"], "Cancelled");
    assert!(done[0]["outcome"].is_null());
    assert!(
        !records
            .iter()
            .any(|r| r["message"]["content"] == "must not complete")
    );
    assert_eq!(provider.finish().len(), 1);
}

#[test]
fn an_idle_turn_uses_the_submitting_views_path_marker_and_environment() {
    if !shell_available() {
        return;
    }
    let tmp = lh_testkit::tempdir();
    let provider = Provider::start(vec![
        chat(None, "A established the runtime"),
        batch(&[("environment", "printf 'B tool ran'")]),
        chat(None, "B environment finished"),
    ]);
    configure(tmp.path(), &provider.url());
    let config = tmp.path().join("config/lh/config.yaml");
    let mut value: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    value["profiles"]["fixture"]["environment"] = json!(["shared-launcher", "-c"]);
    write(&config, value);
    let first = tmp.path().join("first-bin");
    let second = tmp.path().join("second-bin");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&second).unwrap();
    for (dir, tag) in [(&first, "A"), (&second, "B")] {
        script(
            &dir.join("shared-launcher"),
            &format!(
                "printf 'launcher={tag} env=%s\\n' \"$SHARED_FIXTURE_ENV\" > \"$SHARED_FIXTURE_MARKER\"\n\
                 exec /bin/sh \"$@\"\n"
            ),
        );
    }
    let a_marker = tmp.path().join("A-marker");
    let b_marker = tmp.path().join("B-marker");
    let mut a = Pty::with_env(
        tmp.path(),
        &[],
        &[
            ("PATH", first.to_str().unwrap()),
            ("SHARED_FIXTURE_ENV", "synthetic-A"),
            ("SHARED_FIXTURE_MARKER", a_marker.to_str().unwrap()),
        ],
    );
    a.until(&ready());
    a.send(b"create the shared runtime\r");
    provider.arrived(0, &mut [&mut a]);
    provider.reply();
    a.until("A established the runtime");
    a.idle();
    let session = session_path(tmp.path());
    let mut b = Pty::with_env(
        tmp.path(),
        &["--session", session.to_str().unwrap()],
        &[
            ("PATH", second.to_str().unwrap()),
            ("SHARED_FIXTURE_ENV", "synthetic-B"),
            ("SHARED_FIXTURE_MARKER", b_marker.to_str().unwrap()),
        ],
    );
    b.until("A established the runtime");
    b.idle();
    b.send(b"use B's launch environment\r");
    provider.arrived(1, &mut [&mut a, &mut b]);
    provider.reply();
    provider.arrived(2, &mut [&mut a, &mut b]);
    assert_eq!(
        fs::read_to_string(&b_marker).unwrap(),
        "launcher=B env=synthetic-B\n"
    );
    assert!(
        !a_marker.exists(),
        "the runtime reused A's launch variables"
    );
    provider.reply();
    a.until("B environment finished");
    b.until("B environment finished");
    a.idle();
    b.idle();
    a.quit();
    b.quit();
    let records = log(&session);
    completed(&records, 2);
    assert_eq!(
        users(&records),
        ["create the shared runtime", "use B's launch environment"]
    );
    assert_eq!(statuses(&records), [(Some("exited"), None)]);
    let requests = provider.finish();
    assert_eq!(requests.len(), 3);
    assert!(
        messages(&requests[2]).iter().any(|m| {
            m["role"] == "tool" && m["content"].as_str().unwrap().contains("B tool ran")
        })
    );
    for request in requests {
        let body = String::from_utf8(request.body).unwrap();
        assert!(!body.contains("synthetic-A") && !body.contains("synthetic-B"));
    }
}

#[test]
fn switching_sessions_keeps_both_turns_running_and_other_views_selected() {
    if !shell_available() {
        return;
    }
    let tmp = lh_testkit::tempdir();
    let provider = Provider::start(vec![
        chat(None, "first session completed without restarting"),
        chat(None, "second session completed without cancelling"),
    ]);
    configure(tmp.path(), &provider.url());
    let mut a = Pty::start(tmp.path(), &["--name", "switch-first"]);
    a.until(&ready());
    a.send(b"first session work\r");
    provider.arrived(0, &mut [&mut a]);
    a.until_running();
    let first = session_path(tmp.path());
    let mut b = Pty::start(tmp.path(), &["--session", first.to_str().unwrap()]);
    b.until_running();

    a.send(b"/new switch-second\r");
    a.until(&format!("\x1b]2;{NAME} · switch-second\x07"));
    a.send(b"second session work\r");
    // Both complete requests must reach the same peer before either response
    // is released. Serializing, cancelling or restarting on /new cannot pass.
    provider.arrived(1, &mut [&mut a, &mut b]);
    a.until_running();
    let others: Vec<_> = fs::read_dir(tmp.path().join("state/lh/sessions"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path != &first)
        .collect();
    assert_eq!(others.len(), 1);
    let second = &others[0];
    for session in [&first, second] {
        let records = log(session);
        assert_eq!(records.iter().filter(|r| r["type"] == "started").count(), 1);
        assert!(!records.iter().any(|r| r["type"] == "done"));
    }

    // B's current-item marker is an observation of its own selection, not an
    // inference from an unchanged title. A's /new must not move it to second.
    b.send(b"/session\r");
    b.until("› * switch-first");
    b.send(b"\x1b[27u\x15B keeps its first-session draft");
    b.until("B keeps its first-session draft");
    a.send(
        format!(
            "/session {}\r",
            first.file_name().unwrap().to_str().unwrap()
        )
        .as_bytes(),
    );
    a.until(&format!("\x1b]2;{NAME} · switch-first\x07"));
    a.until_running();
    provider.reply_to(0);
    a.until("first session completed without restarting");
    b.until("first session completed without restarting");
    a.idle();
    b.idle();
    completed(&log(&first), 1);
    assert!(!log(second).iter().any(|r| r["type"] == "done"));

    // The second turn is still accepted work while nobody views it. Returning
    // to it must reattach to its original request, not begin another turn.
    a.send(
        format!(
            "/session {}\r",
            second.file_name().unwrap().to_str().unwrap()
        )
        .as_bytes(),
    );
    a.until(&format!("\x1b]2;{NAME} · switch-second\x07"));
    a.until_running();
    provider.reply_to(1);
    a.until("second session completed without cancelling");
    a.idle();
    b.send(b"\x15/session\r");
    b.until("› * switch-first");
    // Esc closes the picker, not its command prefix. Ctrl-D quits only
    // with an empty draft, so explicitly clear the inspection command.
    b.send(b"\x1b[27u\x15");
    a.quit();
    b.quit();

    let first_records = log(&first);
    let second_records = log(second);
    completed(&first_records, 1);
    completed(&second_records, 1);
    assert_eq!(users(&first_records), ["first session work"]);
    assert_eq!(users(&second_records), ["second session work"]);
    assert_eq!(settings(&first)["name"], "switch-first");
    assert_eq!(settings(second)["name"], "switch-second");
    let requests = provider.finish();
    assert_eq!(requests.len(), 2, "switching must not duplicate inference");
    for (request, expected) in requests
        .iter()
        .zip(["first session work", "second session work"])
    {
        let prompts: Vec<_> = messages(request)
            .into_iter()
            .filter(|message| message["role"] == "user")
            .map(|message| message["content"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(prompts, [expected], "session selections shared history");
    }
}

/// A turn that runs while the view is in another session shows its phase and
/// its counted seconds on the way back, and `ctrl-c` still cancels it there.
#[test]
fn switching_away_and_back_shows_the_turn_that_kept_running() {
    let tmp = lh_testkit::tempdir();
    let provider = Provider::start(vec![
        chat(None, "first session completed"),
        chat(None, "second session completed"),
    ]);
    configure(tmp.path(), &provider.url());
    let mut a = Pty::start(tmp.path(), &["--name", "away-first"]);
    a.until(&ready());
    a.send(b"first session work\r");
    provider.arrived(0, &mut [&mut a]);
    provider.reply();
    a.until("first session completed");
    a.idle();
    let first = session_path(tmp.path());
    // A second session, whose turn waits for a reply that is not written yet.
    a.send(b"/new away-second\r");
    a.until(&format!("\x1b]2;{NAME} \u{b7} away-second\x07"));
    a.send(b"second session work\r");
    provider.arrived(1, &mut [&mut a]);
    a.until_running();
    let second = (fs::read_dir(tmp.path().join("state/lh/sessions")).unwrap())
        .map(|entry| entry.unwrap().path())
        .find(|path| *path != first)
        .unwrap();
    // Away: this session's rule shows no phase of its own.
    let first_id = first.file_name().unwrap().to_str().unwrap().to_owned();
    let second_id = second.file_name().unwrap().to_str().unwrap().to_owned();
    a.send(format!("/session {first_id}\r").as_bytes());
    a.until(&format!("\x1b]2;{NAME} \u{b7} away-first\x07"));
    a.absent(" working ");
    // Back: the turn kept running, so the rule names it and counts on.
    a.send(format!("/session {second_id}\r").as_bytes());
    a.until(&format!("\x1b]2;{NAME} \u{b7} away-second\x07"));
    // The rule counts the turn from the time its own record carries, so
    // moving the clock on moves the phase on with it.
    a.until("s \u{2500}");
    let before = seconds(&a.shown());
    lh_testkit::advance(tmp.path(), Duration::from_secs(3));
    a.until(&format!("{}s", before + 3));
    // The key the rule names still stops it.
    a.send(b"\x03");
    a.until("cancelled \u{b7} ");
    a.idle();
    a.quit();
    provider.finish();
}

/// A session another view runs is marked in `/session`, spinner and word both.
#[test]
fn a_running_session_is_marked_in_the_session_list() {
    let tmp = lh_testkit::tempdir();
    let provider = Provider::start(vec![chat(None, "the reply the other view waits for")]);
    configure(tmp.path(), &provider.url());
    let mut busy = Pty::start(tmp.path(), &["--name", "busy-one"]);
    busy.until(&ready());
    busy.send(b"work\r");
    provider.arrived(0, &mut [&mut busy]);
    busy.until_running();
    // A second view lists the sessions while that turn waits for its reply.
    let mut other = Pty::start(tmp.path(), &[]);
    other.until(&ready());
    other.send(b"/session\r");
    other.until("busy-one");
    let shown = other.shown();
    assert!(shown.contains("\u{2884} busy-one"), "{shown:?}");
    assert!(shown.contains("running \u{b7} "), "{shown:?}");
    // No session of its own is marked: the mark is a fact about the log.
    assert_eq!(shown.matches("running \u{b7} ").count(), 1, "{shown:?}");
    other.send(b"\x1b[27u\x15");
    provider.reply();
    busy.until("the reply the other view waits for");
    busy.idle();
    other.quit();
    busy.quit();
    provider.finish();
}

/// The whole seconds the top rule counts beside its phase.
fn seconds(shown: &str) -> u64 {
    let row = (shown.lines())
        .find(|row| row.contains("\u{2500}\u{2500}\u{2500}") && row.contains("s \u{2500}"))
        .unwrap_or_else(|| panic!("no phase: {shown:?}"));
    let word = (row.split_whitespace())
        .find(|word| {
            let digits = word.strip_suffix('s').unwrap_or(word);
            !digits.is_empty() && digits.chars().all(|ch| ch.is_ascii_digit())
        })
        .unwrap_or_else(|| panic!("no seconds: {row:?}"));
    word.trim_end_matches('s').parse().unwrap()
}

/// Only panic cleanup sends cancellation. Normal navigation and quit retain
/// their public detach semantics, including while a child waits for approval.
struct CancelOnPanic {
    views: Vec<(File, PathBuf)>,
}
impl CancelOnPanic {
    fn new(views: &[(&Pty, &Path)]) -> Self {
        Self {
            views: views
                .iter()
                .map(|(view, path)| (view.master.try_clone().unwrap(), path.to_path_buf()))
                .collect(),
        }
    }
}
impl Drop for CancelOnPanic {
    fn drop(&mut self) {
        if !thread::panicking() {
            return;
        }
        for (terminal, _) in &mut self.views {
            let _ = terminal.write_all(b"\x03");
        }
        let _ = lh_testkit::until(|| {
            self.views.iter().all(|(_, path)| {
                let text = fs::read_to_string(path.join("conversation.jsonl")).unwrap_or_default();
                let records: Vec<Value> = text
                    .lines()
                    .filter_map(|line| serde_json::from_str(line).ok())
                    .collect();
                let starts = records.iter().filter(|r| r["type"] == "started").count();
                let ends = records.iter().filter(|r| r["type"] == "done").count();
                starts == ends
            })
        });
    }
}

/// The existing public agent schema: send returns immediately, then wait reads
/// the child through the same session that an independent terminal can open.
fn delegate(prompt: &str) -> Vec<u8> {
    delegate_named(prompt, "send", "wait")
}
fn delegate_named(prompt: &str, send: &str, wait: &str) -> Vec<u8> {
    let calls: Vec<_> = [
        (send, json!({"name":"w","profile":"worker","prompt":prompt})),
        (wait, json!({"wait":["w"]})),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (id, arguments))| {
        json!({"index":index,"id":id,"type":"function",
            "function":{"name":"agent","arguments":arguments.to_string()}})
    })
    .collect();
    response(
        &(events(&[json!({"choices":[{"index":0,"delta":{"tool_calls":calls},
            "finish_reason":"tool_calls"}]})])
            + "data: [DONE]\n\n"),
    )
}

fn team(root: &Path, lead: &Provider, worker: &Provider, worker_policy: Value) {
    configure(root, &lead.url());
    let path = root.join("config/lh/config.yaml");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut parent = config["profiles"]["fixture"].clone();
    let mut child = parent.clone();
    parent["model"] = "lead-model".into();
    parent["agents"] = json!(["worker"]);
    child["model"] = "worker-model".into();
    child["endpoint"] = worker.url().into();
    child["hidden"] = true.into();
    child["policy"] = worker_policy;
    config["default"] = "lead".into();
    config["policy"] = json!({"agent":"allow","shell":"allow"});
    config["profiles"] = json!({"lead":parent,"worker":child});
    write(&path, config);
}

fn tool_text(request: &lh_testkit::Captured, id: &str) -> String {
    let result = messages(request)
        .into_iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == id)
        .unwrap_or_else(|| panic!("missing tool result {id}"));
    result["content"].as_str().unwrap().into()
}

#[test]
fn a_running_delegated_child_shares_approval_with_its_parent_and_another_cli() {
    if !shell_available() {
        return;
    }
    let tmp = lh_testkit::tempdir();
    let lead = Provider::start(vec![
        delegate("approve one child command"),
        chat(None, "parent observed child approval resolution"),
    ]);
    let worker = Provider::start(vec![
        batch(&[("child-ask", "printf x >> shared-child-approved")]),
        chat(None, "child completed its approved command"),
    ]);
    team(tmp.path(), &lead, &worker, json!({}));
    let mut a = Pty::start(tmp.path(), &[]);
    a.until(&ready());
    a.send(b"delegate an approval\r");
    lead.arrived(0, &mut [&mut a]);
    lead.reply();
    worker.arrived(0, &mut [&mut a]);
    let parent = session_path(tmp.path());
    let child = parent.join("agents/w");
    let child_id = format!("{}/w", parent.file_name().unwrap().to_str().unwrap());
    let mut b = Pty::start(tmp.path(), &["--session", &child_id]);
    b.until("approve one child command");
    b.until_running();
    let _cleanup = CancelOnPanic::new(&[(&a, &parent), (&b, &child)]);
    worker.reply();
    a.until("? printf x >> shared-child-approved");
    a.until("child w · ");
    a.until("y runs it once");
    b.until("? printf x >> shared-child-approved");
    b.until("y runs it once");
    assert!(!tmp.path().join("shared-child-approved").exists());
    lh_testkit::advance(tmp.path(), Duration::from_secs(1));
    b.send(b"y");
    worker.arrived(1, &mut [&mut a, &mut b]);
    assert_eq!(
        fs::read(tmp.path().join("shared-child-approved")).unwrap(),
        b"x"
    );

    // Both views must leave the resolved question. Wait for the ordinary
    // prompt redraw before typing: a provider receipt alone does not prove a
    // remote terminal has processed its resolution notification yet.
    a.absent("y runs it once");
    b.absent("y runs it once");
    a.send(b"y-draft");
    a.until("y-draft");
    b.send(b"child resolution draft");
    b.until("child resolution draft");
    for view in [&a, &b] {
        let frame = view.output.rsplit("\x1b(B").next().unwrap();
        assert!(
            !frame.contains("y runs it once"),
            "stale child approval: {frame:?}"
        );
    }
    a.send(b"\x15");
    b.send(b"\x15");
    worker.reply();
    lead.arrived(1, &mut [&mut a, &mut b]);
    lead.reply();
    a.until("parent observed child approval resolution");
    b.until("child completed its approved command");
    a.idle();
    b.idle();
    a.quit();
    b.quit();

    let parent_records = log(&parent);
    let child_records = log(&child);
    completed(&parent_records, 1);
    completed(&child_records, 1);
    assert_eq!(users(&parent_records), ["delegate an approval"]);
    assert_eq!(users(&child_records), ["approve one child command"]);
    assert_eq!(statuses(&child_records), [(Some("exited"), None)]);
    let policies: Vec<_> = child_records
        .iter()
        .filter(|r| r["type"] == "policy")
        .collect();
    assert_eq!(policies.len(), 1);
    assert_eq!(policies[0]["approval"], "allow_once");
    assert_eq!(
        fs::read(tmp.path().join("shared-child-approved")).unwrap(),
        b"x"
    );
    assert!(!b.output.contains("SessionBusy"), "{}", b.output);
    let parent_requests = lead.finish();
    let child_requests = worker.finish();
    assert_eq!(parent_requests.len(), 2);
    assert_eq!(
        child_requests.len(),
        2,
        "opening a child duplicated inference"
    );
    let waited = tool_text(&parent_requests[1], "wait");
    assert!(waited.contains("w (worker): done"), "{waited}");
    assert!(
        waited.contains("child completed its approved command"),
        "{waited}"
    );
}

#[test]
fn direct_multiline_child_input_is_delivered_once_before_the_parent_wait_finishes() {
    if !shell_available() {
        return;
    }
    let tmp = lh_testkit::tempdir();
    let lead = Provider::start(vec![
        delegate("initial delegated child prompt"),
        chat(None, "parent waited for the user intervention"),
    ]);
    let worker = Provider::start(vec![
        chat(None, "child reply before queued intervention"),
        chat(None, "child handled the complete multiline intervention"),
    ]);
    team(tmp.path(), &lead, &worker, json!({"shell":"allow"}));
    let mut a = Pty::start(tmp.path(), &[]);
    a.until(&ready());
    a.send(b"delegate and wait for all accepted child work\r");
    lead.arrived(0, &mut [&mut a]);
    lead.reply();
    worker.arrived(0, &mut [&mut a]);
    let parent = session_path(tmp.path());
    let child = parent.join("agents/w");
    let mut b = Pty::start(tmp.path(), &["--session", child.to_str().unwrap()]);
    b.until_running();
    let _cleanup = CancelOnPanic::new(&[(&a, &parent), (&b, &child)]);
    let queued = "user intervention first line\nsecond line must stay exact";
    b.send(format!("\x1b[200~{queued}\x1b[201~\r").as_bytes());
    b.until("» user intervention first line …");
    assert_eq!(users(&log(&child)), ["initial delegated child prompt"]);
    b.quit();
    worker.reply();
    worker.arrived(1, &mut [&mut a]);
    assert_eq!(
        users(&log(&child)),
        ["initial delegated child prompt", queued]
    );
    assert!(!log(&parent).iter().any(|r| r["type"] == "done"));
    assert!(
        !log(&parent)
            .iter()
            .any(|r| r["message"]["tool_call_id"] == "wait")
    );
    worker.reply();
    lead.arrived(1, &mut [&mut a]);
    lead.reply();
    a.until("parent waited for the user intervention");
    a.idle();
    a.quit();

    let parent_records = log(&parent);
    let child_records = log(&child);
    completed(&parent_records, 1);
    completed(&child_records, 1);
    assert_eq!(
        users(&child_records),
        ["initial delegated child prompt", queued]
    );
    let parent_requests = lead.finish();
    let child_requests = worker.finish();
    assert_eq!(parent_requests.len(), 2);
    assert_eq!(
        child_requests.len(),
        2,
        "direct child input duplicated inference"
    );
    let sent: Vec<_> = messages(&child_requests[1])
        .into_iter()
        .filter(|message| message["role"] == "user")
        .map(|message| message["content"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(sent, ["initial delegated child prompt", queued]);
    let waited = tool_text(&parent_requests[1], "wait");
    assert!(
        waited.contains("child handled the complete multiline intervention"),
        "the parent resumed before accepted follow-up work finished: {waited}"
    );
    assert!(waited.contains("the user sent it 1 message"), "{waited}");
}

#[test]
fn parent_cancellation_stops_linked_but_not_later_independent_child_work() {
    if !shell_available() {
        return;
    }
    let tmp = lh_testkit::tempdir();
    let lead = Provider::start(vec![
        delegate("linked child assignment"),
        chat(None, "cancelled parent must not receive this answer"),
    ]);
    let worker = Provider::start(vec![
        chat(None, "linked child must not complete"),
        chat(None, "independent child survived later parent cancellation"),
    ]);
    team(tmp.path(), &lead, &worker, json!({"shell":"allow"}));
    let mut a = Pty::start(tmp.path(), &[]);
    a.until(&ready());
    a.send(b"delegate linked work\r");
    lead.arrived(0, &mut [&mut a]);
    lead.reply();
    worker.arrived(0, &mut [&mut a]);
    let parent = session_path(tmp.path());
    let child = parent.join("agents/w");
    let child_id = format!("{}/w", parent.file_name().unwrap().to_str().unwrap());
    a.send(format!("/session {child_id}\r").as_bytes());
    // The delegating row already named the child; the switch's own note is the
    // second time it is drawn.
    a.until(&format!("session {child_id}"));
    a.until(&format!("session {child_id}"));
    a.quit();

    // Reopen only after navigation and the last view's detach. Receiving a new
    // stream delta through the original request positively proves survival.
    let mut b = Pty::start(tmp.path(), &["--session", child.to_str().unwrap()]);
    b.until_running();
    worker.stream_text(0, "linked child survived navigation and detach");
    b.until("linked child survived navigation and detach");
    for session in [&parent, &child] {
        assert!(!log(session).iter().any(|r| r["type"] == "done"));
    }
    let mut controller = Pty::start(tmp.path(), &["--session", parent.to_str().unwrap()]);
    // The parent's turn runs: the call it waits on is an unfinished row, which
    // the transcript draws with the spinner rather than as a call that has run.
    controller.until("agent wait for w");
    let _cleanup = CancelOnPanic::new(&[(&controller, &parent), (&b, &child)]);
    controller.send(b"\x03");
    controller.until("cancelled · ");
    b.until("cancelled · ");
    controller.idle();
    b.idle();
    // A view draws the turn's `Done` from the log a poll before it stops
    // treating the run it saw as its own: no phase in the top rule is what
    // says the next prompt is admitted, rather than refused as the turn that
    // just ended. Both prompts below follow this cancellation.
    for view in [&mut controller, &mut b] {
        view.idle();
    }
    worker.expect_closed();
    for session in [&parent, &child] {
        let records = log(session);
        let done: Vec<_> = records.iter().filter(|r| r["type"] == "done").collect();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0]["error"], "Cancelled");
        assert!(done[0]["outcome"].is_null());
    }

    // The old delegation has ended. Starting ordinary work in the now-idle
    // child must not inherit a cancellation link from a later parent turn.
    b.send(b"independent child user task\r");
    worker.arrived(1, &mut [&mut controller, &mut b]);
    b.until_running();
    controller.send(b"another parent task to cancel\r");
    lead.arrived(1, &mut [&mut controller, &mut b]);
    controller.until_running();
    controller.send(b"\x03");
    controller.until("cancelled · ");
    controller.idle();
    lead.expect_closed();
    worker.reply();
    b.until("independent child survived later parent cancellation");
    b.idle();
    controller.quit();
    b.quit();

    let parent_records = log(&parent);
    let child_records = log(&child);
    assert_eq!(
        parent_records
            .iter()
            .filter(|r| r["type"] == "started")
            .count(),
        2
    );
    let parent_done: Vec<_> = parent_records
        .iter()
        .filter(|r| r["type"] == "done")
        .collect();
    assert_eq!(parent_done.len(), 2);
    assert!(parent_done.iter().all(|r| r["error"] == "Cancelled"));
    assert_eq!(
        child_records
            .iter()
            .filter(|r| r["type"] == "started")
            .count(),
        2
    );
    let child_done: Vec<_> = child_records
        .iter()
        .filter(|r| r["type"] == "done")
        .collect();
    assert_eq!(child_done.len(), 2);
    assert_eq!(child_done[0]["error"], "Cancelled");
    assert_eq!(child_done[1]["outcome"], "completed");
    assert!(child_done[1]["error"].is_null());
    assert_eq!(
        users(&child_records),
        ["linked child assignment", "independent child user task"]
    );
    assert_eq!(lead.finish().len(), 2);
    assert_eq!(
        worker.finish().len(),
        2,
        "child navigation restarted inference"
    );
}

/// The shipped MCP worker, with a lifetime witness owned by its actual process.
/// Ordinary test runs do nothing. In fixture mode, dropping the test's socket
/// on panic also ends this process instead of leaving an orphaned MCP server.
#[test]
fn mcp_lifetime_server() {
    let Some(path) = std::env::var_os("LH_SHARED_MCP_LIFETIME") else {
        return;
    };
    let mut lifetime = UnixStream::connect(path).unwrap();
    lifetime
        .write_all(&std::process::id().to_be_bytes())
        .unwrap();
    let _watch = thread::spawn(move || {
        let _ = lifetime.read(&mut [0]);
        std::process::exit(0);
    });
    lh_testkit::mcp_server();
}

#[test]
fn linked_child_keeps_one_actual_mcp_process_across_turns_and_views_then_reaps_it() {
    if !shell_available() {
        return;
    }
    let echo = |id: &str, marker: &str| {
        let call = json!({"index":0,"id":id,"type":"function","function":{
            "name":"mcp","arguments":json!({"server":"fake","tool":"echo",
                "arguments":{"marker":marker}}).to_string()}});
        response(
            &(events(
                &[json!({"choices":[{"index":0,"delta":{"tool_calls":[call]},
                "finish_reason":"tool_calls"}]})],
            ) + "data: [DONE]\n\n"),
        )
    };
    for cancel in [false, true] {
        let tmp = lh_testkit::tempdir();
        let socket = tmp.path().join("mcp-lifetime.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let received = tmp.path().join("mcp-received.jsonl");
        let command = lh_testkit::mcp_command(
            "tui::shared::mcp_lifetime_server",
            &received,
            &lh_testkit::clock(tmp.path()),
            "2025-06-18",
        );
        let lead = Provider::start(vec![
            delegate("first child MCP assignment"),
            delegate_named("second child MCP assignment", "send-again", "wait-again"),
            chat(None, "parent completed both MCP delegations"),
        ]);
        let worker = Provider::start(vec![
            echo("echo-one", "mcp-turn-one"),
            chat(None, "first child MCP turn finished"),
            echo("echo-two", "mcp-turn-two"),
            chat(None, "second child MCP turn finished"),
        ]);
        team(tmp.path(), &lead, &worker, json!({"mcp":"allow"}));
        let config = tmp.path().join("config/lh/config.yaml");
        let mut value: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        value["profiles"]["worker"]["mcp"] = json!(["fake echo"]);
        value["mcp_servers"] = json!({"fake":{"command":command,
            "env":["LH_SHARED_MCP_LIFETIME"]}});
        write(&config, value);
        let env = [("LH_SHARED_MCP_LIFETIME", socket.to_str().unwrap())];
        let mut a = Pty::with_env(tmp.path(), &[], &env);
        a.until(&ready());
        a.send(b"delegate two MCP turns\r");
        lead.arrived(0, &mut [&mut a]);
        lead.reply();
        worker.arrived(0, &mut [&mut a]);
        let parent = session_path(tmp.path());
        let child = parent.join("agents/w");
        let _cleanup = CancelOnPanic::new(&[(&a, &parent)]);
        let mut b = Pty::with_env(tmp.path(), &["--session", child.to_str().unwrap()], &env);
        b.until_running();
        worker.reply();
        worker.arrived(1, &mut [&mut a, &mut b]);

        // The post-tool request proves echo really ran. Capture the lifetime
        // connection of that executable, not an Arc or a UI ownership proxy.
        let mut accepted = None;
        assert!(lh_testkit::until(|| match listener.accept() {
            Ok((stream, _)) => {
                accepted = Some(stream);
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
            Err(error) => panic!("MCP lifetime accept: {error}"),
        }));
        let mut lifetime = accepted.unwrap();
        lifetime.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
        let mut pid = [0; 4];
        lifetime.read_exact(&mut pid).unwrap();
        let pid = u32::from_be_bytes(pid);
        assert!(pid > 0);
        lifetime.set_nonblocking(true).unwrap();
        let assert_alive = |lifetime: &mut UnixStream| {
            let result = lifetime.read(&mut [0]);
            assert!(
                matches!(&result, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
                "MCP process {pid} exited while retained: {result:?}"
            );
        };
        assert_alive(&mut lifetime);
        worker.reply();
        lead.arrived(1, &mut [&mut a, &mut b]);
        b.until("first child MCP turn finished");
        b.idle();
        b.quit();
        completed(&log(&child), 1);
        // With zero child views and no child turn, the still-running parent
        // delegation must retain the process for the next child turn.
        assert_alive(&mut lifetime);
        b = Pty::with_env(tmp.path(), &["--session", child.to_str().unwrap()], &env);
        b.until("first child MCP turn finished");
        b.idle();
        lead.reply();
        worker.arrived(2, &mut [&mut a, &mut b]);
        b.until("second child MCP assignment");
        worker.reply();
        worker.arrived(3, &mut [&mut a, &mut b]);
        assert_alive(&mut lifetime);
        let rpc = lh_testkit::records(&received);
        assert_eq!(
            rpc.iter().filter(|r| r["method"] == "initialize").count(),
            1
        );
        let markers: Vec<_> = rpc
            .iter()
            .filter(|r| r["method"] == "tools/call")
            .map(|r| r["params"]["arguments"]["marker"].as_str().unwrap())
            .collect();
        assert_eq!(markers, ["mcp-turn-one", "mcp-turn-two"]);
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "another MCP process connected"
        );

        if cancel {
            // Cancel while the second accepted child turn still awaits its
            // provider response, not merely after the whole task ended.
            b.quit();
            assert_alive(&mut lifetime);
            a.send(b"\x03");
            a.until("cancelled · ");
            a.idle();
            worker.expect_closed();
            let records = log(&child);
            let done: Vec<_> = records.iter().filter(|r| r["type"] == "done").collect();
            assert_eq!(done.len(), 2);
            assert_eq!(done[0]["outcome"], "completed");
            assert_eq!(done[1]["error"], "Cancelled");
        } else {
            worker.reply();
            lead.arrived(2, &mut [&mut a, &mut b]);
            b.until("second child MCP turn finished");
            b.idle();
            b.quit();
            completed(&log(&child), 2);
            assert_alive(&mut lifetime);
            lead.reply();
            a.until("parent completed both MCP delegations");
            a.idle();
            completed(&log(&parent), 1);
        }
        // The parent terminal stays open: child-resource cleanup cannot rely
        // on exiting every view or shutting down the whole runtime. The worker
        // never closes this socket itself while serving MCP; EOF means exit.
        assert!(
            lh_testkit::until(|| match lifetime.read(&mut [0]) {
                Ok(0) => true,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
                other => panic!("MCP process {pid} lifetime: {other:?}"),
            }),
            "MCP process {pid} outlived quiescence (cancel={cancel})"
        );
        a.quit();
        let parent_requests = lead.finish();
        let child_requests = worker.finish();
        assert_eq!(parent_requests.len(), if cancel { 2 } else { 3 });
        assert_eq!(
            child_requests.len(),
            4,
            "viewing a child duplicated inference"
        );
        assert!(tool_text(&child_requests[1], "echo-one").contains("mcp-turn-one"));
        assert!(tool_text(&child_requests[3], "echo-two").contains("mcp-turn-two"));
        if !cancel {
            let waited = tool_text(&parent_requests[2], "wait-again");
            assert!(
                waited.contains("second child MCP turn finished"),
                "{waited}"
            );
        }
    }
}
