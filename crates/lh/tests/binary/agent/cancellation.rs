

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
    let mut profile = lh_testkit::profile("fixture", &peer.url);
    profile["model"]["provider"]["allow_http"] = json!(true);
    configure(tmp.path(), profile);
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
        .filter(|r| r["message"]["role"] == "user" && r["message"]["prompt"].is_null())
        .count()
}
