//! One daemon per test root. Only the invocation and its address are adapted;
//! records, output and assertions remain the real new-spine facts.
use super::daemon::Owner;
use serde_json::Value;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    io,
    ops::Deref,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command as Native, Output, Stdio},
};

struct Fixture {
    _owner: Owner,
    sessions: BTreeMap<OsString, String>,
}

thread_local! {
    // libtest owns the thread; its exit joins/kills every test-owned daemon.
    static ROOTS: RefCell<BTreeMap<PathBuf, Fixture>> = const { RefCell::new(BTreeMap::new()) };
}

pub(crate) struct Command {
    native: Native,
    root: PathBuf,
    args: Vec<OsString>,
    label: Option<OsString>,
    prepared: bool,
}

impl Command {
    pub(crate) fn new(native: Native, root: &Path) -> Self {
        Self {
            native,
            root: root.into(),
            args: vec![],
            label: None,
            prepared: false,
        }
    }

    pub(crate) fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.args.push(arg.as_ref().into());
        self
    }

    pub(crate) fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for arg in args {
            self.arg(arg);
        }
        self
    }

    pub(crate) fn env(&mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> &mut Self {
        self.native.env(key, value);
        self
    }

    pub(crate) fn envs<I, K, V>(&mut self, vars: I) -> &mut Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self.native.envs(vars);
        self
    }

    pub(crate) fn env_remove(&mut self, key: impl AsRef<OsStr>) -> &mut Self {
        self.native.env_remove(key);
        self
    }

    pub(crate) fn env_clear(&mut self) -> &mut Self {
        self.native.env_clear();
        self
    }

    /// The group the program runs in, as [`Native::process_group`] makes one.
    pub(crate) fn process_group(&mut self, group: i32) -> &mut Self {
        self.native.process_group(group);
        self
    }

    pub(crate) fn stdin(&mut self, stdio: impl Into<Stdio>) -> &mut Self {
        self.native.stdin(stdio);
        self
    }

    pub(crate) fn stdout(&mut self, stdio: impl Into<Stdio>) -> &mut Self {
        self.native.stdout(stdio);
        self
    }

    pub(crate) fn stderr(&mut self, stdio: impl Into<Stdio>) -> &mut Self {
        self.native.stderr(stdio);
        self
    }

    fn prepare(&mut self) {
        assert!(!self.prepared, "a command is spawned only once");
        self.prepared = true;
        if self.args.first().is_some_and(|arg| arg == "run")
            && !(self.args.iter()).any(|arg| arg == "--state-dir" || arg == "--host")
        {
            let option = |name| {
                self.args
                    .windows(2)
                    .find(|pair| pair[0] == name)
                    .map(|pair| pair[1].clone())
            };
            let config = option("--config")
                .map(PathBuf::from)
                .unwrap_or_else(|| self.root.join("config/lh/config.yaml"));
            let config = if config.is_absolute() {
                config
            } else {
                self.native.get_current_dir().unwrap().join(config)
            };
            ROOTS.with_borrow_mut(|roots| {
                let fixture = roots.entry(self.root.clone()).or_insert_with(|| {
                    let owner = Owner::configured(&self.root, &config, &self.native);
                    Fixture {
                        _owner: owner,
                        sessions: BTreeMap::new(),
                    }
                });
                if let Some(at) = self.args.iter().position(|arg| arg == "--session")
                    && let Some(label) = self.args.get(at + 1).cloned()
                {
                    let found = fixture.sessions.get(&label).cloned().or_else(|| {
                        // A spawned client's Created may still be in its pipe.
                        // The only unregistered root belongs to that invocation.
                        let used: Vec<_> = fixture.sessions.values().collect();
                        let entries = std::fs::read_dir(self.root.join("daemon/sessions")).ok()?;
                        let mut ids: Vec<_> = entries
                            .flatten()
                            .filter(|e| e.path().join("log.jsonl").is_file())
                            .filter_map(|e| e.file_name().into_string().ok())
                            .filter(|id| !used.contains(&id))
                            .collect();
                        ids.sort();
                        (ids.len() == 1 && label != "new").then(|| ids.remove(0))
                    });
                    self.label = Some(label.clone());
                    self.args[at + 1] = found.as_deref().unwrap_or("new").into();
                    if let Some(id) = found {
                        fixture.sessions.insert(label, id);
                    }
                }
            });
            self.args.extend([
                OsString::from("--state-dir"),
                self.root.join("daemon").into_os_string(),
            ]);
        }
        self.native.args(&self.args);
    }

    /// The hook the fork runs before the exec, with the trait's own contract.
    ///
    /// # Safety
    ///
    /// The hook runs between the fork and the exec, where only
    /// async-signal-safe calls may run.
    pub(crate) unsafe fn pre_exec(
        &mut self,
        hook: impl FnMut() -> io::Result<()> + Send + Sync + 'static,
    ) -> &mut Self {
        // SAFETY: the caller upholds the hook's contract, as it does for the
        // trait's own.
        unsafe { self.native.pre_exec(hook) };
        self
    }

    /// The program, started as [`lh_testkit::spawn`] starts one: it ends with
    /// the test however the test ends. This is the one fork a test of this
    /// suite takes, and a `Command` here reaches no other.
    pub(crate) fn spawn(&mut self) -> io::Result<lh_testkit::Child> {
        self.prepare();

        lh_testkit::spawn(&mut self.native)
    }

    fn remember(&self, output: &Output) {
        let Some(label) = &self.label else {
            return;
        };
        let created = output
            .stdout
            .split(|b| *b == b'\n')
            .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
            .find(|value| value["type"] == "created")
            .and_then(|v| v["session"].as_str().map(str::to_owned))
            .or_else(|| {
                String::from_utf8_lossy(&output.stderr)
                    .lines()
                    .find_map(|line| line.strip_prefix("session ").map(str::to_owned))
            });
        if let Some(id) = created {
            ROOTS.with_borrow_mut(|roots| {
                roots
                    .get_mut(&self.root)
                    .unwrap()
                    .sessions
                    .insert(label.clone(), id);
            });
        }
    }
}

impl Deref for Command {
    type Target = Native;
    fn deref(&self) -> &Native {
        &self.native
    }
}

pub(crate) fn output(command: &mut Command) -> Output {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let root = command.root.clone();
    let pipe = child.stdout.take().unwrap();
    let stdout = std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Read};
        let mut reader = BufReader::new(pipe);
        let mut bytes = Vec::new();
        loop {
            let mut line = Vec::new();
            if Read::by_ref(&mut reader)
                .take((32 * 1024 * 1024 - bytes.len() + 1) as u64)
                .read_until(b'\n', &mut line)
                .unwrap()
                == 0
            {
                break;
            }
            assert!(
                bytes.len() + line.len() <= 32 * 1024 * 1024,
                "bounded process output"
            );
            if let Ok(down) = serde_json::from_slice::<Value>(&line)
                && let Some(delay) = down["event"]["data"]["record"]["retry_ms"].as_u64()
            {
                // Follow the machine's durable retry deadline, never wall time.
                lh_testkit::advance(&root, std::time::Duration::from_millis(delay));
            }
            bytes.extend(line);
        }
        bytes
    });
    let pipe = child.stderr.take().unwrap();
    let stderr = std::thread::spawn(move || {
        use std::io::Read;
        let mut bytes = Vec::new();
        pipe.take(32 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .unwrap();
        assert!(bytes.len() <= 32 * 1024 * 1024, "bounded process stderr");
        bytes
    });
    let status = lh_testkit::exited(&mut child);
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let output = Output {
        status: child.wait().unwrap(),
        stdout: lh_testkit::joined(stdout),
        stderr: lh_testkit::joined(stderr),
    };
    assert!(status.is_some(), "process did not finish: {output:?}");
    command.remember(&output);
    output
}

pub(crate) fn session(root: &Path) -> PathBuf {
    ROOTS.with_borrow(|roots| {
        if let Some(fixture) = roots.get(root)
            && let Some(id) = fixture.sessions.get(OsStr::new("./session"))
        {
            return root.join("daemon/sessions").join(id);
        }
        let dir = root.join("daemon/sessions");
        let mut entries: Vec<_> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().join("log.jsonl").is_file())
            .map(|e| e.path())
            .collect();
        entries.sort();
        assert!(entries.len() <= 1, "ambiguous test session: {entries:?}");
        entries.pop().unwrap_or_else(|| dir.join("not-created"))
    })
}

pub(crate) fn path(root: impl AsRef<Path>, relative: &str) -> PathBuf {
    let root = root.as_ref();
    let named = ROOTS.with_borrow(|roots| {
        let fixture = roots.get(root)?;
        fixture.sessions.iter().find_map(|(label, id)| {
            let label = label.to_str()?.trim_start_matches("./");
            if relative == label {
                Some(root.join("daemon/sessions").join(id))
            } else {
                relative.strip_prefix(&format!("{label}/")).map(|rest| {
                    root.join("daemon/sessions")
                        .join(id)
                        .join(rest.replace("conversation.jsonl", "log.jsonl"))
                })
            }
        })
    });
    if let Some(path) = named {
        return path;
    }
    if let Some(rest) = relative.strip_prefix("session/") {
        session(root).join(rest.replace("conversation.jsonl", "log.jsonl"))
    } else if relative == "session" {
        session(root)
    } else {
        root.join(relative)
    }
}

pub(crate) fn stop(root: &Path) {
    ROOTS.with_borrow_mut(|roots| {
        roots.remove(root);
    });
}

pub(crate) fn printed(output: &Output) -> Vec<Value> {
    output
        .stdout
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice::<Value>(line).unwrap())
        .filter(|down| down["event"]["type"] == "record")
        .map(|down| down["event"]["data"]["record"].clone())
        .collect()
}
