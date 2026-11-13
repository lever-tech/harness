#[test]
#[ignore = "gap: G19 concurrent run now queues instead of rejecting SessionBusy"]
fn observed_cancellation_stops_batch_and_records_remaining_calls() {
    use std::{io::Read, process::Stdio, thread};
    let looping = "sh -c 'printf x >> counter; printf ready > ready; while :; do :; done'";
    let calls = json!([
        call(0, "one", looping),
        call(1, "two", "sh -c 'printf unsafe > marker'")
    ]);
    let (tmp, peer) = fixture(
        vec![response(&chat(Some(calls))), response(&chat(None))],
        json!({}),
    );
    let dir = tmp.path();
    let mut command = turned(dir, "fixture");
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let reader = thread::spawn(move || stdout.read_to_end(&mut Vec::new()).unwrap());
    let ready = lh_testkit::until(|| dir.join("ready").exists());
    let competing = run_in(dir);
    assert_eq!(competing.status.code(), Some(1));
    assert!(stderr(&competing).contains("SessionBusy"));
    signal(&child, libc::SIGTERM);
    // Startup and the competing-writer probe must not consume the cleanup budget.
    let code = exited(&mut child);
    lh_testkit::joined(reader);
    assert!(ready, "fixture command never started");
    assert_eq!(code, Some(130));
    assert!(!dir.join("marker").exists());
    let log = logged(dir);
    assert!(log.contains(r#""status":"cancelled""#));
    assert!(log.contains(r#""reason":"not_run""#));
    assert!(log.contains("Cancelled"));
    lh_testkit::succeeded(&run_in(dir));
    assert_eq!(read(dir, "counter"), b"x");
    assert!(!dir.join("marker").exists());
    peer.finish();
}

#[test]
fn broken_required_output_is_not_success() {
    use std::{os::unix::net::UnixStream, process::Stdio};
    let (reader, writer) = UnixStream::pair().unwrap();
    drop(reader);
    let tmp = lh_testkit::tempdir();
    let mut command = lh(tmp.path());
    let stdout = Stdio::from(std::os::fd::OwnedFd::from(writer));
    command.arg("--help").stdout(stdout).stderr(Stdio::null());
    assert!(!command.spawn().unwrap().wait().unwrap().success());
}

/// These cancellation fixtures own a CLI child and its isolated authority.
/// Reap the child on every path; a panic must not leave accepted work behind.
struct RunningScript {
    child: std::process::Child,
    root: std::path::PathBuf,
}
impl Drop for RunningScript {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            crate::command::stop(&self.root);
        }
    }
}

#[test]
fn unread_stdout_pipe_does_not_prevent_cancellation() {
    use std::{
        io::{Error, ErrorKind, Read, Write},
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
        process::Stdio,
        sync::mpsc,
    };
    let tmp = lh_testkit::tempdir();
    let (flooded, flooding) = mpsc::channel();
    // Keep an extra request slot: cancellation must not retry or duplicate
    // the inference. The clone keeps the first response open in this thread.
    let peer = Peer::serve(2, move |index, socket| {
        assert_eq!(index, 0, "cancellation started another provider request");
        let chunk = json!({"choices":[{"index":0,"delta":{"content":"x".repeat(64*1024)},"finish_reason":null}]});
        let body = events(&vec![chunk; 8]);
        // No finish reason, [DONE], or complete HTTP body: accepted work
        // cannot legitimately finish before the explicit cancellation.
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len() + 1
        );
        socket.write_all(head.as_bytes()).unwrap();
        socket.write_all(body.as_bytes()).unwrap();
        flooded.send(socket.try_clone().unwrap()).unwrap();
    });
    configure(
        tmp.path(),
        json!({"endpoint":peer.url,"model":"fixture","allow_http":true}),
    );
    let mut fds = [-1; 2];
    // SAFETY: pipe initializes two descriptor slots on success.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: successful pipe returned two new, separately owned descriptors.
    let (reader, writer) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [&reader, &writer] {
        // SAFETY: each descriptor is owned above. Only the child's explicitly
        // duplicated stdout may survive exec, not these fixture copies.
        let protected = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        assert_eq!(protected, 0);
    }
    let mut command = turned(tmp.path(), "fixture");
    let stdout = Stdio::from(writer.try_clone().unwrap());
    command.stdout(stdout).stderr(Stdio::null());
    let mut child = RunningScript {
        child: command.spawn().unwrap(),
        root: tmp.path().into(),
    };
    let mut socket = flooding.recv_timeout(lh_testkit::HANG).unwrap();
    socket.set_nonblocking(true).unwrap();
    // The provider observed the complete request and the flood. Never read
    // stdout: poll its spare writer until the pipe exerts backpressure, without
    // guessing its capacity or sleeping for readiness.
    let fd = writer.as_raw_fd();
    let mut writable = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    let full = lh_testkit::until(|| {
        let running = child.child.try_wait().unwrap().is_none();
        assert!(running, "script exited before cancellation");
        // SAFETY: one writable pollfd for the still-owned stdout pipe.
        let ready = unsafe { libc::poll(&mut writable, 1, 0) };
        if ready < 0 && Error::last_os_error().kind() == ErrorKind::Interrupted {
            return false;
        }
        assert!(ready >= 0, "stdout poll failed: {}", Error::last_os_error());
        let failed = libc::POLLERR | libc::POLLHUP | libc::POLLNVAL;
        assert_eq!(writable.revents & failed, 0);
        ready == 0
    });
    assert!(full, "stdout never reached backpressure");
    signal(&child.child, libc::SIGTERM);
    let code = exited(&mut child.child);
    let closed = lh_testkit::until(|| match socket.read(&mut [0; 1]) {
        Ok(read) => read == 0,
        Err(error) => match error.kind() {
            ErrorKind::WouldBlock | ErrorKind::Interrupted => false,
            ErrorKind::ConnectionReset => true,
            _ => panic!("provider closure: {error}"),
        },
    });
    assert!(
        closed,
        "cancellation did not close the incomplete provider stream"
    );
    drop((reader, writer));
    assert_eq!(code, Some(130));
    assert!(logged(tmp.path()).contains("Cancelled"));
    let log = log(tmp.path());
    assert_eq!(of_type(&log, "started").len(), 1);
    let done = of_type(&log, "done");
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["outcome"], "cancelled");
    assert!(done[0]["failure"].is_null(), "{}", done[0]);
    assert_eq!(peer.stop().len(), 1);
}

fn run_in(path: &Path) -> Output {
    run(path, "next message")
}
fn logged(path: &Path) -> String {
    fs::read_to_string(log_path(path)).unwrap()
}
fn prompts(session: &Path) -> usize {
    let log = records(&session.join("log.jsonl"));
    log.iter()
        .filter(|r| r["message"]["role"] == "user")
        .count()
}
fn write_records(path: &Path, records: &[Value]) {
    let text: String = records.iter().map(|r| format!("{r}\n")).collect();
    fs::write(path, text).unwrap();
}
