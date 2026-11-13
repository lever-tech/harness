use super::*;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    net::TcpStream,
    os::unix::net::UnixStream,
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
