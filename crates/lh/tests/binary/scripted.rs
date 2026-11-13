//! Scripted roots are another real view of the same authority as a terminal.
//! Nested under tui.rs solely to reuse its PTY and gated offline provider.
use super::{Pty, chat, configure, gate, rules, shared};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Child, ExitStatus, Stdio},
};

/// The two scripted workflows need a real stdout pipe: drain it while waiting,
/// or close its only reader deliberately. stderr goes to a private temp file.
/// stdout is a FIFO, not `Stdio::piped()`: std opens FIFO ends with
/// `O_CLOEXEC` atomically, while its macOS pipe sets close-on-exec only after
/// `pipe()`, so a sibling test's concurrent spawn could inherit the reader and
/// keep a deliberately lost stdout alive. [`Script::lose`] closes it.
struct Script {
    child: Child,
    stdout: Option<File>,
    output: Vec<u8>,
    stderr: PathBuf,
    root: PathBuf,
}
impl Script {
    fn start(root: &Path, session: &Path, prompt: &str, name: &str, tag: &str) -> Self {
        Self::start_in(root, root, session, (prompt, name), tag)
    }
    fn start_in(
        root: &Path,
        dir: &Path,
        session: &Path,
        (prompt, name): (&str, &str),
        tag: &str,
    ) -> Self {
        let stderr = root.join(format!("{tag}.stderr"));
        let fifo = root.join(format!("{tag}.stdout"));
        let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `path` is a valid NUL-terminated C string for the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let stdout = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        let writer = OpenOptions::new().write(true).open(&fifo).unwrap();
        let child = crate::lh(root)
            .current_dir(dir)
            .args(["run", "--json", "--session"])
            .arg(session)
            .args(["--prompt", prompt, "--name", name])
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_RUNTIME_DIR", root)
            .stdin(Stdio::null())
            .stdout(Stdio::from(writer))
            .stderr(File::create(&stderr).unwrap())
            .spawn()
            .unwrap();
        Self {
            child,
            stdout: Some(stdout),
            output: Vec::new(),
            stderr,
            root: root.into(),
        }
    }
    /// Close the only reader of stdout: no forking spawn holds a copy past
    /// this, so the script's next write finds its output gone.
    fn lose(&mut self) {
        let _forking = (crate::FORKING.write()).unwrap_or_else(std::sync::PoisonError::into_inner);
        drop(self.stdout.take());
    }
    fn drain(&mut self) {
        let Some(stdout) = self.stdout.as_mut() else {
            return;
        };
        let mut bytes = [0; 8192];
        loop {
            match stdout.read(&mut bytes) {
                Ok(0) => return,
                Ok(count) => {
                    self.output.extend_from_slice(&bytes[..count]);
                    assert!(
                        self.output.len() <= 1024 * 1024,
                        "scripted stdout exceeded its fixture bound"
                    );
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => panic!("scripted stdout: {error}"),
            }
        }
    }
    fn until_text(&mut self, text: &str, views: &mut [&mut Pty]) {
        assert!(
            lh_testkit::until(|| {
                self.drain();
                for view in views.iter_mut() {
                    view.read();
                }
                String::from_utf8_lossy(&self.output).contains(text)
            }),
            "scripted stdout missing {text:?}: {}; stderr: {}",
            String::from_utf8_lossy(&self.output),
            fs::read_to_string(&self.stderr).unwrap()
        );
    }
    fn wait(&mut self, views: &mut [&mut Pty]) -> ExitStatus {
        let mut status = None;
        assert!(
            lh_testkit::until(|| {
                self.drain();
                for view in views.iter_mut() {
                    view.read();
                }
                status = self.child.try_wait().unwrap();
                status.is_some()
            }),
            "script did not exit; stdout: {}; stderr: {}",
            String::from_utf8_lossy(&self.output),
            fs::read_to_string(&self.stderr).unwrap()
        );
        self.drain();
        status.unwrap()
    }
    fn events(&self) -> Vec<Value> {
        self.output
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect()
    }
}
impl Drop for Script {
    fn drop(&mut self) {
        if std::thread::panicking() {
            crate::command::stop(&self.root);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn assert_requests(requests: &[lh_testkit::Captured], prompt: &str, expected: usize) {
    assert_eq!(
        requests.len(),
        expected,
        "scripted root duplicated inference or queued rejected work"
    );
    for request in requests {
        let body = lh_testkit::body(request);
        let users: Vec<_> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "user")
            .map(|message| message["content"].as_str().unwrap())
            .collect();
        assert_eq!(users, [prompt]);
    }
}
fn idle(root: &Path) {
    assert!(
        lh_testkit::until(|| lh_testkit::runtime_socket(root).is_none()),
        "scripted root retained an idle runtime"
    );
}

#[test]
#[ignore = "gap: G19 scripted cancellation/detach/busy/preflight scenarios depend on old authority/PTY coupling"]
fn scripted_interrupt_and_terminate_cancel_the_accepted_root_not_just_its_view() {
    for (signal, tag) in [(libc::SIGINT, "interrupt"), (libc::SIGTERM, "terminate")] {
        let tmp = lh_testkit::tempdir();
        let provider = shared::Provider::start(vec![chat(None, "must not complete")]);
        configure(tmp.path(), &provider.url());
        let session = tmp.path().join("state/lh/sessions/scripted-signal");
        let prompt = "cancel this accepted scripted root on an explicit signal";
        let mut script = Script::start(tmp.path(), &session, prompt, "signalled script", tag);
        provider.arrived(0, &mut []);
        provider.stream_text(0, "scripted signal request is live");
        script.until_text("scripted signal request is live", &mut []);
        // SAFETY: only this owned, unreaped CLI child is signalled, after
        // its own output positively identified the accepted live request.
        assert_eq!(unsafe { libc::kill(script.child.id() as i32, signal) }, 0);
        assert_eq!(script.wait(&mut []).code(), Some(130), "{tag}");
        provider.expect_closed();
        idle(tmp.path());
        let events = script.events();
        let done: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "done")
            .collect();
        assert_eq!(done.len(), 1, "{tag}");
        assert_eq!(done[0]["error"], "Cancelled", "{tag}");
        let records = lh_testkit::records(&session.join("conversation.jsonl"));
        assert_eq!(
            records
                .iter()
                .filter(|record| record["type"] == "started")
                .count(),
            1,
            "{tag}"
        );
        let done: Vec<_> = records
            .iter()
            .filter(|record| record["type"] == "done")
            .collect();
        assert_eq!(done.len(), 1, "{tag}");
        assert_eq!(done[0]["error"], "Cancelled", "{tag}");
        assert_requests(&provider.finish(), prompt, 1);
    }
}

#[test]
#[ignore = "gap: G19 scripted cancellation/detach/busy/preflight scenarios depend on old authority/PTY coupling"]
fn scripted_stdout_loss_or_hangup_detaches_while_accepted_work_finishes_without_views() {
    if !Path::new("/bin/sh").is_file() {
        eprintln!("skipping scripted output-loss/hangup fixture: /bin/sh is missing");
        return;
    }
    for loss in ["stdout", "hangup"] {
        let tmp = lh_testkit::tempdir();
        let command = "exec 3< gate; printf started > scripted-call-started; \
            IFS= read -r token <&3; printf x >> scripted-detached-effect; \
            printf finished > scripted-call-finished";
        let provider = shared::Provider::start(vec![
            lh_testkit::response(&lh_testkit::chat(Some(json!([lh_testkit::call(
                0,
                "scripted-detach-call",
                command
            )])))),
            chat(
                None,
                "accepted script finished after losing its only output view",
            ),
        ]);
        configure(tmp.path(), &provider.url());
        rules(tmp.path(), json!({"shell":{(command):"allow"}}));
        gate(tmp.path());
        struct Release {
            pipe: File,
            root: PathBuf,
            dispatched: bool,
        }
        impl Drop for Release {
            fn drop(&mut self) {
                if self.dispatched {
                    let _ = self.pipe.write_all(b"cleanup\n");
                    let _ = lh_testkit::until(|| {
                        self.root.join("scripted-call-finished").is_file()
                            || lh_testkit::runtime_socket(&self.root).is_none()
                    });
                }
            }
        }
        let mut release = Release {
            pipe: OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(tmp.path().join("gate"))
                .unwrap(),
            root: tmp.path().into(),
            dispatched: false,
        };
        let session = tmp.path().join("state/lh/sessions/scripted-detached");
        let prompt = "finish accepted scripted work after its output view disappears";
        let mut script = Script::start(tmp.path(), &session, prompt, "detached script", "detached");
        script.drain();
        provider.arrived(0, &mut []);
        script.drain();
        if loss == "stdout" {
            script.lose();
        }
        release.dispatched = true;
        provider.reply();
        assert!(
            lh_testkit::until(|| {
                script.drain();
                tmp.path().join("scripted-call-started").is_file()
            }),
            "the accepted shell never reached its gate: {loss}"
        );
        if loss == "hangup" {
            // SAFETY: signal only this owned, unreaped real CLI child. HUP
            // means loss of its view; it is not an INT/TERM cancel request.
            let sent = unsafe { libc::kill(script.child.id() as i32, libc::SIGHUP) };
            assert_eq!(sent, 0);
        }
        let status = script.wait(&mut []);
        if loss == "hangup" {
            assert_eq!(status.code(), Some(130));
        }
        assert!(
            !tmp.path().join("scripted-call-finished").exists(),
            "work finished before the output-loss barrier: {loss}"
        );
        let log = session.join("conversation.jsonl");
        let waiting = lh_testkit::records(&log);
        assert!(
            !waiting.iter().any(|record| record["type"] == "done"),
            "view loss cancelled accepted work: {loss}, {status:?}"
        );
        release.pipe.write_all(b"finish\n").unwrap();
        assert!(lh_testkit::until(|| tmp
            .path()
            .join("scripted-call-finished")
            .is_file()));
        release.dispatched = false;
        provider.arrived(1, &mut []);
        provider.reply();
        assert!(
            lh_testkit::until(|| fs::read_to_string(&log).is_ok_and(|text| text
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|record| record["type"] == "done" && record["outcome"] == "completed"))),
            "accepted work did not complete after {loss}"
        );
        idle(tmp.path());
        assert_eq!(
            fs::read(tmp.path().join("scripted-detached-effect")).unwrap(),
            b"x"
        );
        let records = lh_testkit::records(&log);
        assert_eq!(
            records
                .iter()
                .filter(|record| record["type"] == "started")
                .count(),
            1
        );
        let done: Vec<_> = records
            .iter()
            .filter(|record| record["type"] == "done")
            .collect();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0]["outcome"], "completed");
        assert!(done[0]["error"].is_null());
        assert!(records.iter().any(|r| r["message"]["role"] == "assistant"
            && r["message"]["content"]
                == "accepted script finished after losing its only output view"));
        assert_requests(&provider.finish(), prompt, 2);
    }
}
