//! Scripted roots are another real view of the same authority as a terminal.
use crate::gated_provider as shared;
use lh_testkit::{events, response, write};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, ExitStatus, Stdio},
};

/// Scripted commands need a real stdout pipe: drain it while waiting,
/// or close its only reader deliberately. stderr goes to a private temp file.
/// stdout is a FIFO, not `Stdio::piped()`: std opens FIFO ends with
/// `O_CLOEXEC` atomically, while its macOS pipe sets close-on-exec only after
/// `pipe()`, so a sibling test's concurrent spawn could inherit the reader and
/// keep a deliberately lost stdout alive. [`Script::lose`] closes it.
pub(super) struct Script {
    child: Child,
    stdout: Option<File>,
    pub(super) output: Vec<u8>,
    pub(super) stderr: PathBuf,
    pub(super) owner: crate::daemon::Owner,
}
impl Script {
    fn start(root: &Path, prompt: &str, tag: &str) -> Self {
        Self::begin(root, prompt, tag, false)
    }

    /// A run of one prompt in a new session: at the daemon's socket, or
    /// `through` the command that reaches it, as the leader of a process
    /// group of its own, which a terminal's Ctrl-C would signal whole.
    fn begin(root: &Path, prompt: &str, tag: &str, through: bool) -> Self {
        let state = root.join("daemon");
        let mut command = crate::lh(root);
        command.args(["run", "--json"]);

        if through {
            command.arg("--host").arg(crate::reach(&state));
            command.process_group(0);
        } else {
            command.arg("--state-dir").arg(&state);
        }
        command.args(["--session", "new", "--prompt", prompt]);

        let owner =
            crate::daemon::Owner::configured(root, &root.join("config/lh/config.yaml"), &command);
        Self::spawn(root, &mut command, tag, owner)
    }

    /// Captures any command on the same bounded pipe fixture.
    pub(super) fn spawn(
        root: &Path,
        command: &mut crate::command::Command,
        tag: &str,
        owner: crate::daemon::Owner,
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
        command
            .stdin(Stdio::null())
            .stdout(Stdio::from(writer))
            .stderr(File::create(&stderr).unwrap());
        let child = crate::forked(command);
        Self {
            child,
            stdout: Some(stdout),
            output: Vec::new(),
            stderr,
            owner,
        }
    }
    /// Close the only reader of stdout: no forking spawn holds a copy past
    /// this, so the script's next write finds its output gone.
    pub(super) fn lose(&mut self) {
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
    pub(super) fn until_text(&mut self, text: &str) {
        assert!(
            lh_testkit::until(|| {
                self.drain();
                String::from_utf8_lossy(&self.output).contains(text)
            }),
            "scripted stdout missing {text:?}: {}; stderr: {}",
            String::from_utf8_lossy(&self.output),
            fs::read_to_string(&self.stderr).unwrap()
        );
    }
    pub(super) fn wait(&mut self) -> ExitStatus {
        let mut status = None;
        assert!(
            lh_testkit::until(|| {
                self.drain();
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
        // The first says what the session works with, and nobody sent it.
        assert_eq!(users.len(), 2, "{users:?}");
        assert!(users[0].starts_with("[`shell`: "), "{users:?}");
        assert_eq!(users[1], prompt);
    }
}
#[test]
fn scripted_interrupt_and_terminate_cancel_the_accepted_root_not_just_its_view() {
    // The last is Ctrl-C at a client of a daemon elsewhere: the command
    // that reaches it gets the signal too, and still carries the request.
    for (signal, tag, through) in [
        (libc::SIGINT, "interrupt", false),
        (libc::SIGTERM, "terminate", false),
        (libc::SIGINT, "interrupt-through", true),
    ] {
        let tmp = lh_testkit::tempdir();
        let provider = shared::Provider::start(vec![chat(None, "must not complete")]);
        configure(tmp.path(), &provider.url());
        let prompt = "cancel this accepted scripted root on an explicit signal";
        let mut script = Script::begin(tmp.path(), prompt, tag, through);
        provider.arrived(0);
        let session = fs::read_dir(tmp.path().join("daemon/sessions"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        provider.stream_text(0, "scripted signal request is live");
        script.until_text("scripted signal request is live");
        let id = script.child.id() as i32;
        let whom = if through { -id } else { id };
        // SAFETY: only this owned, unreaped CLI child is signalled, or the
        // group it leads, after its own output positively identified the
        // accepted live request.
        assert_eq!(unsafe { libc::kill(whom, signal) }, 0);
        assert_eq!(script.wait().code(), Some(130), "{tag}");
        provider.expect_closed();
        assert!(script.owner.alive());
        let events: Vec<Value> = script
            .events()
            .into_iter()
            .filter_map(|down| {
                down["event"]["data"]["record"]
                    .is_object()
                    .then(|| down["event"]["data"]["record"].clone())
            })
            .collect();
        let done: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "done")
            .collect();
        assert_eq!(done.len(), 1, "{tag}");
        assert_eq!(done[0]["outcome"], "cancelled", "{tag}");
        let records = lh_testkit::records(&session.join("log.jsonl"));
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
        assert_eq!(done[0]["outcome"], "cancelled", "{tag}");
        assert_requests(&provider.finish(), prompt, 1);
    }
}

#[test]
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
        let prompt = "finish accepted scripted work after its output view disappears";
        let mut script = Script::start(tmp.path(), prompt, "detached");
        script.drain();
        provider.arrived(0);
        let session = fs::read_dir(tmp.path().join("daemon/sessions"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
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
        let status = script.wait();
        if loss == "hangup" {
            assert_eq!(status.code(), Some(130));
        }
        assert!(
            !tmp.path().join("scripted-call-finished").exists(),
            "work finished before the output-loss barrier: {loss}"
        );
        let log = session.join("log.jsonl");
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
        provider.arrived(1);
        provider.reply();
        assert!(
            lh_testkit::until(|| fs::read_to_string(&log).is_ok_and(|text| text
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|record| record["type"] == "done" && record["outcome"] == "completed"))),
            "accepted work did not complete after {loss}"
        );
        assert!(script.owner.alive());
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

pub(super) fn configure(root: &Path, endpoint: &str) {
    let dir = root.join("config/lh");
    fs::create_dir_all(&dir).unwrap();
    let mut profile = lh_testkit::profile("fixture", endpoint);
    profile["model"]["provider"]["allow_http"] = json!(true);
    profile["model"]["context_tokens"] = json!(10000);
    profile["model"]["cost"] = json!({"input_usd_per_million": 1.0, "output_usd_per_million": 2.0});
    // Commands run through the POSIX shell, as in agent.rs:
    // only a test that says so needs bash.
    profile["shells"] = lh_testkit::default_shell(lh_testkit::sh());
    profile["policy"] = json!({"shell": {(ALLOW): "allow"}});
    // The status line measures against the threshold, not the
    // window: 1.1k of 8k here, a reply this fixture never
    // reaches, so no compaction runs; the compaction tests set
    // their own.
    profile["compact_threshold"] = json!(8000);
    write(&dir.join("config.yaml"), lh_testkit::single(profile));
}
/// A rule for the commands these tests send: a plain command with plain
/// arguments, or one `sh -c` script in quotes.
const ALLOW: &str = r"(mkdir|touch|printf|cat|sleep|pwd|true)( [^;&|<>$`()\n]*)?|sh -c '[^']*'";
fn rules(root: &Path, policy: Value) {
    let (path, mut config) = config_file(root);
    config["profiles"]["fixture"]["policy"] = policy;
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

pub(super) fn config_file(root: &Path) -> (PathBuf, Value) {
    let path = root.join("config/lh/config.yaml");
    let config = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    (path, config)
}
