use super::*;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    net::TcpStream,
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    sync::mpsc::{self, Receiver},
    thread,
    time::Instant,
};

/// Each socket gate is reached only after the complete request was read.
/// The peer keeps accepting while the test holds replies, so independent
/// sessions can reach the provider concurrently. Drop closes every held socket
/// to release accepted work on panic, rather than orphaning a blocked runtime.
pub(crate) struct Provider {
    peer: Option<Peer>,
    reached: Receiver<(usize, TcpStream)>,
    held: RefCell<BTreeMap<usize, TcpStream>>,
    current: Cell<Option<usize>>,
    replies: Vec<Vec<u8>>,
}
impl Provider {
    pub(crate) fn start(replies: Vec<Vec<u8>>) -> Self {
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
    pub(crate) fn url(&self) -> String {
        format!("{}/model", self.peer.as_ref().unwrap().url)
    }
    /// Drain every active terminal while waiting: redraw output can otherwise
    /// fill its PTY before the UI reads Enter and starts the provider request.
    /// Reading leaves each terminal's match position unchanged.
    pub(crate) fn arrived(&self, expected: usize, views: &mut [&mut Pty]) {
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
                let output = views
                    .iter()
                    .map(|view| (view.child.id(), view.output.len(), view.tail()));
                let output: Vec<_> = output.collect();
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
    pub(crate) fn reply(&self) {
        self.reply_to(self.current.get().unwrap());
    }
    fn reply_to(&self, index: usize) {
        let mut stream = self.held.borrow_mut().remove(&index).unwrap();
        stream.write_all(&self.replies[index]).unwrap();
    }
    /// Start a deliberately incomplete SSE response. Observing this text is a
    /// positive liveness barrier; explicit cancellation must close the socket.
    pub(crate) fn stream_text(&self, index: usize, text: &str) {
        let piece = events(&[json!({"choices":[{"index":0,
            "delta":{"content":text},"finish_reason":null}]})]);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
             Content-Length: 100000\r\nConnection: close\r\n\r\n{piece}"
        );
        let mut held = self.held.borrow_mut();
        held.get_mut(&index)
            .unwrap()
            .write_all(response.as_bytes())
            .unwrap();
    }
    pub(crate) fn expect_closed(&self) {
        let current = self.current.get().unwrap();
        let mut stream = self.held.borrow_mut().remove(&current).unwrap();
        lh_testkit::until_closed(&mut stream, || {});
    }
    pub(crate) fn finish(mut self) -> Vec<lh_testkit::Captured> {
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

fn messages(request: &lh_testkit::Captured) -> Vec<Value> {
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    body["messages"].as_array().unwrap().clone()
}
fn of<'a>(records: &'a [Value], kind: &str) -> Vec<&'a Value> {
    records.iter().filter(|r| r["type"] == kind).collect()
}
fn prompts(request: &lh_testkit::Captured) -> Vec<Value> {
    let users = messages(request)
        .into_iter()
        .filter(|m| m["role"] == "user");
    users.map(|m| m["content"].clone()).collect()
}
fn users(records: &[Value]) -> Vec<&str> {
    let users = records
        .iter()
        .filter(|record| record["message"]["role"] == "user");
    users
        .map(|record| record["message"]["content"].as_str().unwrap())
        .collect()
}
fn completed(records: &[Value], turns: usize) {
    let done = of(records, "done");
    assert_eq!((of(records, "started").len(), done.len()), (turns, turns));
    assert!(
        done.iter()
            .all(|r| r["outcome"] == "completed" && r["error"].is_null())
    );
}

#[test]
#[ignore = "gap: G18 concurrent terminal input and MCP lifetime need daemon-backed PTY orchestration"]
fn another_view_queues_input_and_accepted_work_finishes_with_no_views() {
    let tmp = lh_testkit::tempdir();
    let replies = vec![
        chat(None, "first shared response"),
        chat(None, "queued shared response"),
    ];
    let provider = Provider::start(replies);
    configure(tmp.path(), &provider.url());
    let mut a = Pty::start(tmp.path(), &[]);
    a.until(&ready());
    a.send(b"initial shared prompt\r");
    provider.arrived(0, &mut [&mut a]);
    let session = session_path(tmp.path());
    let at = ["--session", session.to_str().unwrap()];
    let mut b = Pty::start(tmp.path(), &at);
    b.until_running();
    let queued = "queued from B\nsecond line kept exactly";
    b.send(format!("\x1b[200~{queued}\x1b[201~\r").as_bytes());
    // The pending-row marker acknowledges submission, unlike the draft echo.
    b.until("» queued from B …");
    assert_eq!(users(&log(&session)), ["initial shared prompt"]);
    provider.reply();
    provider.arrived(1, &mut [&mut a, &mut b]);
    a.quit();
    b.quit();
    provider.reply();
    let done = || {
        log(&session)
            .iter()
            .any(|r| r["type"] == "done" && r["outcome"] == "completed")
    };
    assert!(
        lh_testkit::until(done),
        "accepted work did not finish without views"
    );
    let mut c = Pty::start(tmp.path(), &at);
    c.until("queued shared response");
    c.idle();
    c.quit();
    let records = log(&session);
    completed(&records, 1);
    assert_eq!(users(&records), ["initial shared prompt", queued]);
    let reply = |r: &&Value| r["message"]["content"] == "queued shared response";
    assert_eq!(
        records.iter().find(reply).unwrap()["message"]["role"],
        "assistant"
    );
    let requests = provider.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(prompts(&requests[1]), ["initial shared prompt", queued]);
}

#[test]
#[ignore = "gap: G18 concurrent terminal input and MCP lifetime need daemon-backed PTY orchestration"]
fn another_view_explicitly_cancels_the_same_provider_request() {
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
    assert_eq!(of(&records, "started").len(), 1);
    let done = of(&records, "done");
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
#[ignore = "gap: G18 concurrent terminal input and MCP lifetime need daemon-backed PTY orchestration"]
fn an_idle_turn_uses_the_submitting_views_path_marker_and_environment() {
    let tmp = lh_testkit::tempdir();
    let call = batch(&[("environment", "printf 'B tool ran'")]);
    let (established, finished) = (
        chat(None, "A established the runtime"),
        chat(None, "B environment finished"),
    );
    let provider = Provider::start(vec![established, call, finished]);
    configure(tmp.path(), &provider.url());
    let (config, mut value) = config_file(tmp.path());
    value["profiles"]["fixture"]["shell"] = lh_testkit::shell(&json!(["shared-launcher", "-c"]));
    write(&config, value);
    // Each view's PATH finds its own launcher, which records its tag and
    // the view's variable in that view's marker.
    let view = |tag: &str, args: &[&str]| {
        let bin = tmp.path().join(format!("{tag}-bin"));
        fs::create_dir(&bin).unwrap();
        let mark = "printf 'launcher=%s env=%s\\n' \"$TAG\" \"$SHARED_FIXTURE_ENV\" > \"$SHARED_FIXTURE_MARKER\"";
        script(
            &bin.join("shared-launcher"),
            &format!("TAG={tag}\n{mark}\nexec /bin/sh \"$@\"\n"),
        );
        let (env, marker) = (
            format!("synthetic-{tag}"),
            tmp.path().join(format!("{tag}-marker")),
        );
        let path = ("PATH", bin.to_str().unwrap());
        let vars = [
            path,
            ("SHARED_FIXTURE_ENV", env.as_str()),
            ("SHARED_FIXTURE_MARKER", marker.to_str().unwrap()),
        ];
        (Pty::with_env(tmp.path(), args, &vars), marker)
    };
    let (mut a, a_marker) = view("A", &[]);
    a.until(&ready());
    a.send(b"create the shared runtime\r");
    provider.arrived(0, &mut [&mut a]);
    provider.reply();
    a.until("A established the runtime");
    a.idle();
    let session = session_path(tmp.path());
    let (mut b, b_marker) = view("B", &["--session", session.to_str().unwrap()]);
    b.until("A established the runtime");
    b.idle();
    b.send(b"use B's launch environment\r");
    provider.arrived(1, &mut [&mut a, &mut b]);
    provider.reply();
    provider.arrived(2, &mut [&mut a, &mut b]);
    let marked = fs::read_to_string(&b_marker).unwrap();
    assert_eq!(marked, "launcher=B env=synthetic-B\n");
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
    let prompts = ["create the shared runtime", "use B's launch environment"];
    assert_eq!(users(&records), prompts);
    assert_eq!(statuses(&records), [(Some("exited"), None)]);
    let requests = provider.finish();
    assert_eq!(requests.len(), 3);
    let ran =
        |m: &Value| m["role"] == "tool" && m["content"].as_str().unwrap().contains("B tool ran");
    assert!(messages(&requests[2]).iter().any(ran));
    for request in requests {
        let body = String::from_utf8(request.body).unwrap();
        assert!(!body.contains("synthetic-A") && !body.contains("synthetic-B"));
    }
}

#[test]
#[ignore = "gap: G16 terminal row-layout/repaint budget and session-list integration need new PTY assertions"]
fn switching_sessions_keeps_both_turns_running_and_other_views_selected() {
    let tmp = lh_testkit::tempdir();
    let first_done = "first session completed without restarting";
    let provider = Provider::start(vec![chat(None, first_done), chat(None, "never sent")]);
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
    let sessions = fs::read_dir(tmp.path().join("state/lh/sessions")).unwrap();
    let others: Vec<_> = sessions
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
    let id = |path: &Path| path.file_name().unwrap().to_str().unwrap().to_owned();
    a.send(format!("/session {}\r", id(&first)).as_bytes());
    a.until(&format!("\x1b]2;{NAME} · switch-first\x07"));
    a.until_running();
    provider.reply_to(0);
    a.until(first_done);
    b.until(first_done);
    a.idle();
    b.idle();
    completed(&log(&first), 1);
    assert!(!log(second).iter().any(|r| r["type"] == "done"));
    // Away: this session's rule shows no phase of its own.
    a.absent(" working ");
    // The second turn is still accepted work while nobody views it. Returning
    // to it reattaches to its original request, not another turn: the rule
    // names it and counts from the time its own record carries, so moving
    // the clock on moves the phase on with it.
    a.send(format!("/session {}\r", id(second)).as_bytes());
    a.until(&format!("\x1b]2;{NAME} · switch-second\x07"));
    a.until("s \u{2500}");
    let before = seconds(&a.shown());
    lh_testkit::advance(tmp.path(), Duration::from_secs(3));
    a.until(&format!("{}s", before + 3));
    a.send(b"\x03");
    a.until("cancelled \u{b7} ");
    a.idle();
    b.send(b"\x15/session\r");
    b.until("› * switch-first");
    // Esc closes the picker, not its command prefix. Ctrl-D quits only
    // with an empty draft, so explicitly clear the inspection command.
    b.send(b"\x1b[27u\x15");
    a.quit();
    b.quit();
    completed(&log(&first), 1);
    assert_eq!(users(&log(&first)), ["first session work"]);
    assert_eq!(users(&log(second)), ["second session work"]);
    assert_eq!(settings(&first)["name"], "switch-first");
    assert_eq!(settings(second)["name"], "switch-second");
    let requests = provider.finish();
    assert_eq!(requests.len(), 2);
    for (request, expected) in requests
        .iter()
        .zip(["first session work", "second session work"])
    {
        assert_eq!(prompts(request), [expected]);
    }
}

#[test]
#[ignore = "gap: G16 terminal row-layout/repaint budget and session-list integration need new PTY assertions"]
fn a_running_session_is_marked_in_the_session_list() {
    let tmp = lh_testkit::tempdir();
    let provider = Provider::start(vec![chat(None, "the reply the other view waits for")]);
    configure(tmp.path(), &provider.url());
    let mut busy = Pty::start(tmp.path(), &["--name", "busy-one"]);
    busy.until(&ready());
    busy.send(b"work\r");
    provider.arrived(0, &mut [&mut busy]);
    busy.until_running();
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
                    .filter_map(|l| serde_json::from_str(l).ok())
                    .collect();
                of(&records, "started").len() == of(&records, "done").len()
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
    let send = (send, json!({"name":"w","profile":"worker","prompt":prompt}));
    let calls = [send, (wait, json!({"wait":["w"]}))]
        .into_iter()
        .enumerate();
    let calls = calls.map(|(index, (id, arguments))| {
        json!({"index":index,"id":id,"type":"function",
            "function":{"name":"agent","arguments":arguments.to_string()}})
    });
    let calls: Vec<_> = calls.collect();
    let delta =
        json!({"choices":[{"index":0,"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]});
    response(&(events(&[delta]) + "data: [DONE]\n\n"))
}

fn team(root: &Path, lead: &Provider, worker: &Provider, worker_policy: Value) {
    configure(root, &lead.url());
    let (path, mut config) = config_file(root);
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
    let mut messages = messages(request).into_iter();
    let result = messages.find(|m| m["role"] == "tool" && m["tool_call_id"] == id);
    let result = result.unwrap_or_else(|| panic!("missing tool result {id}"));
    result["content"].as_str().unwrap().into()
}

#[test]
#[ignore = "gap: G14 cross-process child cancellation and detach scenario needs new attach orchestration"]
fn a_running_delegated_child_shares_approval_with_its_parent_and_another_cli() {
    let tmp = lh_testkit::tempdir();
    let lead = vec![
        delegate("approve one child command"),
        chat(None, "parent observed child approval resolution"),
    ];
    let lead = Provider::start(lead);
    let ask = batch(&[("child-ask", "printf x >> shared-child-approved")]);
    let worker = Provider::start(vec![
        ask,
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
    b.until("\x1b]777;notify;lh;approval waiting (");
    assert!(!tmp.path().join("shared-child-approved").exists());
    lh_testkit::advance(tmp.path(), Duration::from_secs(1));
    b.send(b"y");
    worker.arrived(1, &mut [&mut a, &mut b]);
    let approved = || fs::read(tmp.path().join("shared-child-approved")).unwrap();
    assert_eq!(approved(), b"x");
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
        let frame = view.output.rsplit("\x1b[?2026h").next().unwrap();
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
    let policies = of(&child_records, "policy");
    assert_eq!(policies.len(), 1);
    assert_eq!(policies[0]["approval"], "allow_once");
    assert_eq!(approved(), b"x");
    assert!(!b.output.contains("SessionBusy"), "{}", b.output);
    let parent_requests = lead.finish();
    let child_requests = worker.finish();
    assert_eq!(parent_requests.len(), 2);
    assert_eq!(child_requests.len(), 2);
    let waited = tool_text(&parent_requests[1], "wait");
    let says = waited.contains("w (worker): done")
        && waited.contains("child completed its approved command");
    assert!(says, "{waited}");
}
