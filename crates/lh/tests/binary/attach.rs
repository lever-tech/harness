//! The real attach executable, its controlling tty, and the process on the socket.
use super::daemon::{self, Owner};
use lh_client::{
    protocol::{Down, Event, Live, Up},
    record::Record,
    roster::Brief,
};
use lh_testkit::{HANG, Peer, TempDir, call, chat, response, tempdir, write};
use serde_json::{Value, json};
use std::os::unix::process::ExitStatusExt;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    path::Path,
    process::Stdio,
    sync::mpsc,
    time::{Duration, Instant},
};

const LEAVE: &[u8] = b"\x1b[?1049l";
const ANSWERS: &str = "y allow n deny esc later";

fn fixture(provider: &Peer) -> TempDir {
    let root = tempdir();
    daemon::settings(root.path(), provider);

    // Share the daemon fixture, but exercise the default policy, not an explicit ask rule.
    let path = root.path().join("config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["profiles"]["fixture"]
        .as_object_mut()
        .unwrap()
        .remove("policy");
    write(&path, config);
    assert!(root.path().join("daemon/daemon.sock").as_os_str().len() < 104);
    root
}

/// The session the border means: the border ends with what the session
/// is called, as every client calls it (`roster::label`), and the owner
/// knows a session before its first message, when it has only a draft.
fn whole(state: &Path, border: &str) -> Option<String> {
    let mut connection = lh_daemon::client::open(&state.join("daemon.sock"), true).ok()?;
    connection.send(&Up::Watch).ok()?;

    loop {
        let Ok(Down::Briefs { briefs }) = connection.events.recv_timeout(HANG) else {
            continue;
        };
        let briefs: BTreeMap<String, Brief> = briefs
            .into_iter()
            .map(|brief| (brief.id.clone(), brief))
            .collect();

        let called = |id: &&String| {
            let label = lh_view::roster::label(&briefs, id);
            // The name ends the border, before its frame's space and rule.
            let before = border.strip_suffix(label.as_str());

            before.is_some_and(|before| before.is_empty() || before.ends_with([' ', '─']))
        };
        let mut ids = briefs.keys().filter(called);

        let id = ids.next()?.clone();
        return ids.next().is_none().then_some(id);
    }
}

fn journal(state: &Path, session: &str) -> Vec<Record> {
    let mut parts = session.split('/');
    let mut path = state.join("sessions").join(parts.next().unwrap());
    for child in parts {
        path = path.join("agents").join(child);
    }
    let Ok(bytes) = fs::read(path.join("log.jsonl")) else {
        return Vec::new();
    };
    bytes
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| line.ends_with(b"\n"))
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

fn turns(state: &Path, session: &str) -> usize {
    journal(state, session)
        .iter()
        .filter(|record| matches!(record, Record::Done(_)))
        .count()
}

#[derive(Default)]
struct Screen {
    rows: Vec<String>,
    row: usize,
    column: usize,
    pending: Vec<u8>,
    updating: bool,
}

impl Screen {
    fn feed(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
        let mut used = 0;
        while used < self.pending.len() {
            let rest = &self.pending[used..];
            if rest[0] == 0x1b {
                if rest.len() < 2 {
                    break;
                }
                assert!(
                    matches!(rest[1], b'[' | b']'),
                    "unexpected escape: {rest:?}"
                );
                let Some(length) = crate::terminal_frames::sequence(rest) else {
                    let limit = if rest.get(1) == Some(&b']') {
                        140_000
                    } else {
                        128
                    };
                    assert!(rest.len() < limit, "unterminated escape: {rest:?}");
                    break;
                };

                // Titles, statuses and notifications are terminal metadata, never cells in the history.
                if rest.get(1) == Some(&b']') {
                    let body = &rest[2..length];
                    assert!(
                        body.starts_with(b"2;")
                            || body.starts_with(b"9;")
                            || body.starts_with(b"7501;state=")
                            || body.starts_with(b"7577;pid=")
                            || body.starts_with(b"52;c;"),
                        "unexpected OSC: {rest:?}"
                    );
                    used += length;
                    continue;
                }

                let command = rest[length - 1];
                let parameters = String::from_utf8(rest[2..length - 1].to_vec()).unwrap();
                self.control(command, &parameters);
                used += length;
                continue;
            }
            let length = match rest[0] {
                0..=0x7f => 1,
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => panic!("invalid UTF-8: {rest:?}"),
            };
            if rest.len() < length {
                break;
            }
            let ch = std::str::from_utf8(&rest[..length])
                .unwrap()
                .chars()
                .next()
                .unwrap();
            match ch {
                '\r' => self.column = 0,
                '\n' => {
                    self.row = (self.row + 1).min(23);
                    self.column = 0;
                }
                ch if !ch.is_control() => {
                    self.rows.resize_with(24, String::new);
                    let row = &mut self.rows[self.row];
                    let mut chars: Vec<char> = row.chars().collect();
                    chars.resize(chars.len().max(self.column + 1), ' ');
                    chars[self.column] = ch;
                    *row = chars.into_iter().collect();
                    self.column = (self.column + 1).min(90);
                }
                _ => {}
            }
            used += length;
        }
        self.pending.drain(..used);
        assert!(self.pending.len() < 140_000);
    }

    fn control(&mut self, command: u8, parameters: &str) {
        match command {
            b'H' => {
                let mut numbers = parameters
                    .split(';')
                    .map(|n| n.parse::<usize>().unwrap_or(1).saturating_sub(1));
                self.row = numbers.next().unwrap_or(0).min(23);
                self.column = numbers.next().unwrap_or(0).min(89);
            }
            b'K' => {
                self.rows.resize_with(24, String::new);
                self.rows[self.row] = self.rows[self.row].chars().take(self.column).collect();
            }
            b'h' if parameters == "?2026" => self.updating = true,
            b'l' if parameters == "?2026" => self.updating = false,
            b'h' if parameters == "?1049" => self.rows.clear(),
            b't' if matches!(parameters, "22;0" | "23;0") => {}
            b'm' | b'h' | b'l' | b'u' => {}
            _ => panic!("unexpected CSI: {parameters}{command}"),
        }
    }

    fn text(&self) -> String {
        self.rows.join("\n")
    }

    fn complete(&self) -> bool {
        !self.updating && self.pending.is_empty()
    }
}

struct Pty {
    child: lh_testkit::Child,
    master: File,
    _slave: File,
    before: libc::termios,
    output: Vec<u8>,
    screen: Screen,
}

impl Pty {
    fn attach(root: &Path, state: &Path, session: Option<&str>) -> Self {
        Self::with_env(root, state, session, &[])
    }

    fn with_env(root: &Path, state: &Path, session: Option<&str>, env: &[(&str, &str)]) -> Self {
        let named: Vec<&str> = session.iter().flat_map(|id| ["--session", id]).collect();

        Self::command(root, state, "attach", &named, env)
    }

    fn command(root: &Path, state: &Path, kind: &str, more: &[&str], env: &[(&str, &str)]) -> Self {
        let mut command = crate::lh(root);
        if !kind.is_empty() {
            command.arg(kind);
        }
        command.arg("--state-dir").arg(state);
        if root.join("config.json").exists() {
            command.args(["--config", "config.json"]);
        } else if root.join("config").is_file() {
            command.args(["--config", "config"]);
        }
        command.args(more);
        Self::spawn(command, env)
    }

    /// A client that reaches the owner through `host`, as a person elsewhere
    /// does: no state directory of its own stands on this machine.
    fn remote(root: &Path, host: &str, session: Option<&str>, env: &[(&str, &str)]) -> Self {
        let mut command = crate::lh(root);
        command.args(["attach", "--host", host]);
        if let Some(session) = session {
            command.args(["--session", session]);
        }
        Self::spawn(command, env)
    }

    /// A shell running `line` as the person would, from `dir`: the line a
    /// client leaves on is a command, and this is that command run.
    fn line(dir: &Path, line: &str, env: &[(&str, &str)]) -> Self {
        // Whole, because the child's own `PATH` is the person's: the shell
        // has to be found before the line's first word is.
        let mut native = std::process::Command::new("/bin/sh");
        native.current_dir(dir).args(["-c", line]);
        Self::spawn(crate::command::Command::new(native, dir), env)
    }

    /// That command at a terminal of its own, which is the controlling one.
    fn spawn(mut command: crate::command::Command, env: &[(&str, &str)]) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 24,
            ws_col: 90,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: valid descriptor outputs and optional winsize; openpty owns both returned fds.
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut size,
            )
        };
        assert_eq!(opened, 0);
        // SAFETY: successful openpty returned two fresh descriptors.
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            // SAFETY: live descriptor, integer flags, no pointer arguments.
            assert_eq!(
                // SAFETY: live descriptor; F_SETFD takes integer flags.
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        // SAFETY: live master; reads must never block while collecting a frame.
        assert_eq!(
            // SAFETY: live master; F_SETFL takes integer flags.
            unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
            0
        );
        let before = modes(&master);
        command
            .env("TERM", "xterm-256color")
            .envs(env.iter().copied())
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
        let fd = slave.as_raw_fd();
        // SAFETY: this hook only calls async-signal-safe libc operations between fork and exec.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0 || libc::ioctl(fd, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = crate::forked(&mut command);
        Self {
            child,
            master,
            _slave: slave,
            before,
            output: Vec::new(),
            screen: Screen::default(),
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).unwrap();
    }

    fn read(&mut self) {
        let mut bytes = [0u8; 8192];
        for _ in 0..128 {
            match self.master.read(&mut bytes) {
                Ok(0) => break,
                Ok(count) => {
                    assert!(
                        self.output.len() + count <= 4 * 1024 * 1024,
                        "unbounded tty output"
                    );
                    self.output.extend_from_slice(&bytes[..count]);
                    self.screen.feed(&bytes[..count]);
                }
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        || error.raw_os_error() == Some(libc::EIO) =>
                {
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => panic!("pty read: {error}"),
            }
        }
    }

    fn poll(&self, deadline: Instant) -> bool {
        let millis = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(20) as i32;
        let mut fd = libc::pollfd {
            fd: self.master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized writable pollfd with a live descriptor.
        let result = unsafe { libc::poll(&mut fd, 1, millis.max(1)) };
        assert!(result >= 0 || io::Error::last_os_error().kind() == io::ErrorKind::Interrupted);
        result > 0
    }

    #[track_caller]
    fn until(&mut self, what: &str, mut predicate: impl FnMut(&mut Self) -> bool) {
        let deadline = Instant::now() + HANG;
        loop {
            self.read();
            let status = self.child.try_wait().unwrap();
            if self.screen.complete() && predicate(self) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "waiting for {what}; screen:\n{}\nbytes: {:?}",
                self.screen.text(),
                String::from_utf8_lossy(&self.output)
            );
            assert!(
                status.is_none(),
                "client exited {status:?} before {what}; screen:\n{}",
                self.screen.text()
            );
            self.poll(deadline);
        }
    }

    fn shown(&mut self, text: &str) {
        self.until(text, |pty| pty.screen.text().contains(text));
    }

    fn session(&mut self, state: &Path) -> String {
        let mut session = None;
        self.until("session border", |pty| {
            // The border ends, before its space and rule, with where the
            // person is.
            session = pty
                .screen
                .rows
                .iter()
                .map(|line| line.trim_end_matches(['─', ' ']))
                .find_map(|border| whole(state, border));
            session.is_some()
        });
        session.unwrap()
    }

    fn finished(&mut self, state: &Path, session: &str, expected: usize) {
        self.until("durable completed turn", |_| {
            turns(state, session) == expected
        });
        assert!(
            journal(state, session)
                .iter()
                .filter_map(|record| match record {
                    Record::Done(done) => Some(done),
                    _ => None,
                })
                .all(|done| done.outcome == lh_client::record::Outcome::Completed)
        );
    }

    /// What the client said past the terminal it gave back: the one line that
    /// opens the session it was showing again.
    fn again(&self) -> &str {
        let at = self
            .output
            .windows(LEAVE.len())
            .rposition(|window| window == LEAVE)
            .expect("the terminal given back")
            + LEAVE.len();

        std::str::from_utf8(&self.output[at..]).expect("text after the leave")
    }

    fn exit(&mut self) {
        let mut status = None;
        self.until("client exit", |pty| {
            status = pty.child.try_wait().unwrap();
            status.is_some()
        });
        assert_eq!(
            status.unwrap().code(),
            Some(0),
            "screen: {}",
            self.screen.text()
        );
        self.read();
        // The terminal is the person's again before anything is said of it,
        // and what is said is one line: the command that opens what it showed.
        let said = self.again();
        assert!(
            said.strip_suffix('\n')
                .is_some_and(|line| line.starts_with("lh ")
                    && line.contains(" --session ")
                    && !line.contains('\n')),
            "the leave, and then the one line this client leaves on: {said:?} of {:?}",
            String::from_utf8_lossy(&self.output)
        );
        let after = modes(&self.master);
        // PENDIN is a driver-owned reprocessing bit, not a mode the application sets.
        assert_eq!(
            after.c_lflag & !libc::PENDIN,
            self.before.c_lflag & !libc::PENDIN
        );
        assert_eq!(after.c_iflag, self.before.c_iflag);
        assert_eq!(after.c_oflag, self.before.c_oflag);
        assert_eq!(after.c_cflag, self.before.c_cflag);
        assert_eq!(after.c_cc, self.before.c_cc);
    }

    fn quit(&mut self) {
        self.send(b"\x11");
        self.exit();
    }

    /// The machine is going: the client is ended by `signal`, as a hangup or
    /// a shutdown ends it.
    fn signal(&mut self, signal: libc::c_int) {
        // SAFETY: this process's own child, by the pid it was given.
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, signal);
        }
    }

    /// Waits for the client to be ended by `signal`, and reads what it wrote
    /// to its terminal before it was.
    fn ended_by(&mut self, signal: libc::c_int) {
        let deadline = Instant::now() + HANG;
        let status = loop {
            self.read();
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "waiting for the signal to end the client; screen:\n{}",
                self.screen.text()
            );
            self.poll(deadline);
        };
        self.read();
        assert_eq!(
            status.signal(),
            Some(signal),
            "the signal goes on: {:?}",
            String::from_utf8_lossy(&self.output)
        );
        // The terminal is the person's again before anything is said of it.
        let after = modes(&self.master);
        assert_eq!(
            after.c_lflag & !libc::PENDIN,
            self.before.c_lflag & !libc::PENDIN
        );
    }
}

impl Drop for Pty {
    /// A killed client leaves only once what it wrote to its terminal is
    /// taken: waiting for it without reading would wait for ever.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let mut bytes = [0u8; 8192];

        while let Ok(None) = self.child.try_wait() {
            if self.master.read(&mut bytes).is_err() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

fn modes(file: &File) -> libc::termios {
    // SAFETY: initialized storage is filled by tcgetattr before use.
    let mut modes = unsafe { std::mem::zeroed() };
    // SAFETY: live tty and writable termios storage.
    assert_eq!(unsafe { libc::tcgetattr(file.as_raw_fd(), &mut modes) }, 0);
    modes
}

#[test]
fn attach_prompt_quit_and_reattach_keep_history_and_owner() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let root = fixture(&provider);
    let (mut owner, connection) = Owner::start(root.path());
    drop(connection);
    let mut first = Pty::attach(root.path(), &owner.state, None);
    let session = first.session(&owner.state);

    first.send(b"a terminal prompt\r");
    first.shown("a terminal prompt");
    first.shown("finished");
    first.finished(&owner.state, &session, 1);
    first.quit();
    // The line the client leaves on names the session it showed, and where it
    // was found: the two are what a person needs to be back in it.
    assert_eq!(
        first.again().trim_end(),
        format!(
            "lh --config {} --state-dir {} --session {session}",
            root.path().join("config.json").display(),
            owner.state.display()
        )
    );
    assert!(owner.alive());
    assert!(owner.state.join("daemon.sock").exists());

    let mut second = Pty::attach(root.path(), &owner.state, Some(&session));
    assert_eq!(second.session(&owner.state), session);
    second.shown("a terminal prompt");
    second.shown("finished");
    second.quit();
    assert!(owner.alive());
    assert_eq!(provider.finish().len(), 1);
}

/// A terminal that asks what would bring the client back is told, once the
/// session holds something, and told there is nothing as the person quits.
/// What it gave to be told by is no program's that lh starts.
#[test]
fn a_terminal_that_asks_is_told_the_command_that_reopens_the_session() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let root = fixture(&provider);
    let (owner, connection) = Owner::start(root.path());
    drop(connection);
    let editor = root.path().join("editor.sh");
    let script = "#!/bin/sh\nprintf 'token <%s>' \"$OSC7577_TOKEN\" > \"$1\"\n";
    fs::write(&editor, script).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o700);
    fs::set_permissions(&editor, mode).unwrap();

    let env = [
        ("OSC7577_TOKEN", "a-token-of-twenty-two-or-more"),
        ("VISUAL", ""),
        ("EDITOR", editor.to_str().unwrap()),
    ];
    let mut tty = Pty::with_env(root.path(), &owner.state, None, &env);
    let session = tty.session(&owner.state);
    assert!(!String::from_utf8_lossy(&tty.output).contains("7577;"));

    tty.send(b"hello\r");
    tty.finished(&owner.state, &session, 1);
    tty.until("the command", |pty| {
        String::from_utf8_lossy(&pty.output).contains(":argv=")
    });
    let output = String::from_utf8_lossy(&tty.output).into_owned();
    let argv = output
        .split_once(":argv=")
        .and_then(|(_, rest)| rest.split_once(':'))
        .unwrap()
        .0;
    let words: Vec<String> = argv
        .split(',')
        .map(|word| {
            let bytes = lh_core::base64::unstandard(word).expect("base64");
            String::from_utf8(bytes).expect("a word")
        })
        .collect();
    assert_eq!(words[words.len() - 2..], ["--session", session.as_str()]);
    assert!(Path::new(&words[0]).is_absolute(), "{words:?}");

    tty.send(b"\x07");
    tty.shown("token <>");
    tty.quit();
    let output = String::from_utf8_lossy(&tty.output);
    assert!(output.contains(":clear=1:mac="), "{output:?}");
    assert_eq!(output.matches(":argv=").count(), 1);
    assert_eq!(provider.finish().len(), 1);
}

/// A directory a shell finds `lh` in: this build's binary, under the name the
/// line a client leaves begins with.
fn on_path(dir: &Path) -> String {
    let binary = std::env::var("LH_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_lh").into());
    let binary = std::path::absolute(&binary).expect("the binary's place");
    let link = dir.join("lh");

    std::os::unix::fs::symlink(&binary, &link).expect("a link to lh");
    dir.to_string_lossy().into_owned()
}

/// The line a client leaves on is a command, not a description: a shell runs
/// it from another directory, with `lh` where a shell finds it, and the
/// session the other client showed is the one that opens. Once for a session
/// this machine keeps, and once for one an owner elsewhere holds.
#[test]
fn the_line_a_client_leaves_opens_the_session_it_showed() {
    let provider = Peer::start(vec![]);
    let root = fixture(&provider);
    let (mut owner, connection) = Owner::start(root.path());
    drop(connection);

    // Another directory entirely, with this build's lh on its path.
    let elsewhere = tempdir();
    let path = on_path(elsewhere.path());
    // A session this machine holds the state of: the line says the state
    // directory, and the configuration the client read.
    let mut near = Pty::attach(root.path(), &owner.state, None);
    let session = near.session(&owner.state);
    near.quit();
    let line = near.again().trim_end().to_owned();
    assert!(line.starts_with("lh --config "), "{line}");
    assert!(line.contains(" --state-dir "), "{line}");
    assert!(line.ends_with(&format!(" --session {session}")), "{line}");

    let mut shell = Pty::line(elsewhere.path(), &line, &[("PATH", &path)]);
    assert_eq!(shell.session(&owner.state), session, "{line}");
    shell.quit();

    // A session an owner elsewhere holds: the line says the command that
    // reaches it, and none of this machine's state directory.
    let mut far = Pty::remote(root.path(), &crate::reach(&owner.state), None, &[]);
    let held = far.session(&owner.state);
    far.quit();
    let line = far.again().trim_end().to_owned();
    assert!(line.starts_with("lh --host "), "{line}");
    // The state directory the far command names is its own, and no flag of
    // this machine's stands on the line beside it.
    assert!(!line.contains(" --config "), "{line}");
    assert!(line.ends_with(&format!(" --session {held}")), "{line}");

    let mut shell = Pty::line(elsewhere.path(), &line, &[("PATH", &path)]);
    assert_eq!(shell.session(&owner.state), held, "{line}");
    shell.quit();

    assert!(owner.alive());
    assert_eq!(provider.finish().len(), 0);
}

/// The plain command is the same client under another name, and it leaves the
/// same line: the session it showed, by the command that opens it again.
#[test]
fn the_plain_command_leaves_the_line_that_opens_its_session_again() {
    let provider = Peer::start(vec![]);
    let root = fixture(&provider);
    let (mut owner, connection) = Owner::start(root.path());
    drop(connection);
    let mut tty = Pty::command(root.path(), &owner.state, "", &[], &[]);
    let session = tty.session(&owner.state);

    tty.quit();
    assert_eq!(
        tty.again().trim_end(),
        format!(
            "lh --config {} --state-dir {} --session {session}",
            root.path().join("config.json").display(),
            owner.state.display()
        )
    );
    assert!(owner.alive());
    assert_eq!(provider.finish().len(), 0);
}

#[test]
fn what_the_command_line_asks_for_is_done_in_the_session_it_opens() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let root = fixture(&provider);
    let (owner, connection) = Owner::start(root.path());
    drop(connection);

    let asked = ["--name", "errand", "--prompt", "said on the way in"];
    let mut tty = Pty::command(root.path(), &owner.state, "attach", &asked, &[]);

    // The session is known by its name, and the prompt needed no key.
    tty.shown("errand");
    tty.shown("said on the way in");
    tty.shown("finished");

    let made = fs::read_dir(owner.state.join("sessions")).unwrap();
    let session = made.last().unwrap().unwrap().file_name();
    let session = session.to_str().unwrap();
    tty.finished(&owner.state, session, 1);
    tty.quit();

    // An effort is one of the words a config has for it.
    let mut command = crate::lh(root.path());
    command.args(["--effort", "great", "--state-dir", "daemon"]);
    let refused = super::command::output(&mut command);
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("argument: --effort great"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );

    assert_eq!(provider.finish().len(), 1);
}

#[test]
fn attach_approval_allow_then_later_return_and_deny() {
    let provider = Peer::start(vec![
        response(&chat(Some(json!([call(
            0,
            "allow-one",
            "printf ran > approved"
        )])))),
        response(&chat(None)),
        response(&chat(Some(json!([call(
            0,
            "deny-two",
            "printf unsafe > forbidden"
        )])))),
        response(&chat(None)),
    ]);
    let root = fixture(&provider);
    let (owner, connection) = Owner::start(root.path());
    drop(connection);
    let mut tty = Pty::attach(root.path(), &owner.state, None);
    let session = tty.session(&owner.state);

    tty.send(b"first\r");
    tty.shown("allow? ");
    tty.shown(ANSWERS);
    assert!(!root.path().join("approved").exists());
    tty.send(b"y");
    tty.shown("finished");
    tty.finished(&owner.state, &session, 1);
    assert_eq!(
        fs::read_to_string(root.path().join("approved")).unwrap(),
        "ran"
    );

    tty.send(b"second\r");
    tty.shown("allow? ");
    tty.shown(ANSWERS);
    tty.send(b"\x1b");
    tty.shown("approval deferred");
    assert!(!root.path().join("forbidden").exists());
    // The next session that needs the person: Alt+`.` is `ESC .`.
    tty.send(b"\x1b.");
    tty.shown(ANSWERS);
    tty.send(b"n");
    tty.finished(&owner.state, &session, 2);
    assert!(!root.path().join("forbidden").exists());
    let policies: Vec<_> = journal(&owner.state, &session)
        .into_iter()
        .filter_map(|record| match record {
            Record::Policy(policy) => Some(policy),
            _ => None,
        })
        .collect();
    assert_eq!(policies.len(), 2);
    assert_eq!(
        policies[0].approval,
        Some(lh_core::policy::Approval::AllowOnce)
    );
    assert_eq!(policies[1].approval, Some(lh_core::policy::Approval::Deny));
    tty.quit();
    assert_eq!(provider.finish().len(), 4);
}

#[test]
fn attach_pre_question_key_cannot_grant_approval() {
    let (started, arrived) = mpsc::channel();
    let (release, waiting) = mpsc::channel();
    let provider = Peer::serve(2, move |index, stream| {
        if index == 0 {
            started.send(()).unwrap();
            waiting.recv_timeout(HANG).unwrap();
            stream
                .write_all(&response(&chat(Some(json!([call(
                    0,
                    "late",
                    "printf unsafe > forbidden"
                )])))))
                .unwrap();
        } else {
            stream.write_all(&response(&chat(None))).unwrap();
        }
    });
    let root = fixture(&provider);
    let (owner, mut connection) = Owner::start(root.path());
    let mut tty = Pty::attach(root.path(), &owner.state, None);
    let session = tty.session(&owner.state);
    tty.send(b"go\r");
    tty.until("provider request held", |_| arrived.try_recv().is_ok());

    tty.send(b"y");
    tty.until("early y in draft", |pty| {
        pty.screen.rows.last().is_some_and(|row| row.trim() == "y")
    });
    release.send(()).unwrap();
    tty.shown("allow? ");
    tty.shown(ANSWERS);
    assert!(!root.path().join("forbidden").exists());

    // A fresh owner snapshot is a positive barrier, not a timed guess that no call ran.
    connection
        .send(&Up::Subscribe {
            session: session.clone(),
            after: None,
        })
        .unwrap();
    let mut asked = false;
    for _ in 0..8 {
        match daemon::next(&connection) {
            Down::Event {
                event: Event::Live(Live::Asked { call, .. }),
                ..
            } => {
                assert_eq!(call, "late");
                asked = true;
                break;
            }
            Down::Event {
                event: Event::Record { record, .. },
                ..
            } if matches!(record.as_ref(), Record::Done(_)) => panic!("early y completed the turn"),
            _ => {}
        }
    }
    assert!(asked, "question no longer open");
    assert_eq!(turns(&owner.state, &session), 0);
    assert!(
        !journal(&owner.state, &session)
            .iter()
            .any(|record| matches!(record, Record::Policy(_)))
    );
    tty.send(b"n");
    tty.finished(&owner.state, &session, 1);
    assert!(!root.path().join("forbidden").exists());
    tty.quit();
    assert_eq!(provider.finish().len(), 2);
}

#[test]
fn attach_goes_on_as_the_same_client_when_the_owner_is_replaced() {
    let provider = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    let root = fixture(&provider);
    let (mut owner, connection) = Owner::start(root.path());
    drop(connection);
    let mut tty = Pty::attach(root.path(), &owner.state, None);
    let session = tty.session(&owner.state);

    tty.send(b"before the loss\r");
    tty.finished(&owner.state, &session, 1);

    // The owner goes. The client has another started and follows the
    // session again, with nothing asked of the person.
    owner.stop(libc::SIGTERM);
    let socket = owner.state.join("daemon.sock");
    let mut another = None;
    tty.until("another owner", |tty| {
        another = lh_testkit::runtime_pid(&socket);
        another.is_some() && !tty.screen.text().contains("connection to lh")
    });

    tty.send(b"after the loss\r");
    tty.finished(&owner.state, &session, 2);
    tty.shown("before the loss");
    tty.shown("after the loss");
    tty.quit();

    daemon::end(&owner.state, another.unwrap());
    assert_eq!(provider.finish().len(), 2);
}

/// A hangup ends the client, and what was typed in it is the owner's before
/// it goes: the screen is the person's again first, so anything said of the
/// draft is a line they can read.
#[test]
fn a_hangup_keeps_what_is_typed_before_the_signal_ends_the_client() {
    let provider = Peer::start(vec![]);
    let root = fixture(&provider);
    let (owner, _connection) = Owner::start(root.path());
    let mut tty = Pty::attach(root.path(), &owner.state, None);
    let session = tty.session(&owner.state);

    tty.send(b"half a thought");
    tty.shown("half a thought");

    tty.signal(libc::SIGHUP);
    tty.ended_by(libc::SIGHUP);

    // Nothing of it was left only in the client that went.
    let draft = owner.state.join("sessions").join(&session).join("draft");
    let kept = fs::read(&draft).unwrap_or_else(|error| panic!("{}: {error}", draft.display()));
    let kept = String::from_utf8_lossy(&kept);
    assert!(kept.contains("half a thought"), "{kept:?}");

    // The owner kept it, and said so: there is nothing to report.
    let said = String::from_utf8_lossy(&tty.output);
    assert!(
        !said.contains("did not say it kept it"),
        "a draft the owner kept is not reported as unkept: {said:?}"
    );
}

#[test]
fn a_spare_record_the_session_never_reads_is_said_by_the_stats_panel_alone() {
    let provider = Peer::start(vec![]);
    let root = fixture(&provider);
    // Two records the selected profile never reads: a spare profile naming a
    // model that is not there, and a provider nothing uses with a key the
    // schema does not know. Reading a file for billing reads every one of
    // them; a session reads the profile it runs, and opens.
    let path = root.path().join("config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["providers"] =
        json!({"unused": {"endpoint": "https://unused.invalid", "surplus": true}});
    config["profiles"]["spare"] = json!({"model": "models/missing"});
    write(&path, &config);

    let (owner, mut connection) = Owner::start(root.path());
    let session = daemon::create(&mut connection, false);
    drop(connection);

    let mut tty = Pty::attach(root.path(), &owner.state, Some(&session));

    assert_eq!(tty.session(&owner.state), session);

    // The panel is where the file is read as a whole, and where its failure is
    // said: no dollar is drawn from a file it could not read.
    tty.send(b"\x10");
    tty.send(b"stats\r");
    tty.send(b"\r");
    tty.shown("the configuration could not be read");
    tty.quit();
}

#[test]
fn attach_without_tty_fails_before_starting_an_owner() {
    let provider = Peer::start(vec![]);
    let root = fixture(&provider);
    let state = root.path().join("daemon");
    let mut child = crate::forked(
        crate::lh(root.path())
            .args(["attach", "--state-dir"])
            .arg(&state)
            .args(["--config", "config.json"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    );
    drop(child.stdin.take());
    let deadline = Instant::now() + HANG;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("non-tty attach hung");
        }
        let mut fd = libc::pollfd {
            fd: child.stderr.as_ref().unwrap().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: live stderr pipe, initialized writable pollfd; no fixed sleep.
        unsafe {
            libc::poll(&mut fd, 1, 20);
        }
    }
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("TerminalRequiresTty"),
        "{output:?}"
    );
    assert!(!state.join("daemon.sock").exists());
    assert!(!state.join(".daemon.lock").exists());
    assert_eq!(provider.finish().len(), 0);
}

#[test]
fn attach_screen_reads_fragmented_frames_without_stale_suffixes() {
    let mut screen = Screen::default();
    for byte in "\x1b[?2026h\x1b[23;1H─ session ─ old badge\x1b[0m\x1b[K".as_bytes() {
        screen.feed(&[*byte]);
    }
    assert!(!screen.complete());
    screen.feed(b"\x1b[?2026l");
    assert!(screen.complete());
    assert_eq!(screen.rows[22], "─ session ─ old badge");

    screen.feed("\x1b[?2026h\x1b[23;1H─ session ─\x1b[K\x1b[24;1Hé\x1b[?2026l".as_bytes());
    assert_eq!(screen.rows[22], "─ session ─");
    assert_eq!(screen.rows[23], "é");
    assert!(screen.complete());
}

#[path = "attach/appearance.rs"]
mod appearance;

#[path = "attach/sharing.rs"]
mod sharing;

/// The independent terminal issues staged Ctrl+C: first cancels the parent
/// without stopping its child, second cancels the child too.
pub(crate) fn stop_tree(root: &Path, state: &Path, session: &str) {
    let mut tty = Pty::attach(root, state, Some(session));
    assert_eq!(tty.session(state), session);
    tty.shown("1 agent at work");
    let cancelled = |id: &str| {
        journal(state, id).iter().any(|record| {
            matches!(
                record,
                Record::Done(done) if done.outcome == lh_client::record::Outcome::Cancelled
            )
        })
    };
    let child = format!("{session}/w");
    tty.send(b"\x03");
    tty.until("parent cancelled", |_| cancelled(session));
    assert!(
        !cancelled(&child),
        "first Ctrl+C should stop only the primary session"
    );
    tty.send(b"\x03");
    tty.until("child cancelled", |_| cancelled(&child));
    tty.quit();
}

#[test]
fn an_unknown_session_on_a_pty_fails_before_changing_terminal_modes() {
    let provider = Peer::start(vec![]);
    let root = fixture(&provider);
    let (mut owner, connection) = Owner::start(root.path());
    drop(connection);
    let mut tty = Pty::attach(root.path(), &owner.state, Some("nosuch"));
    let mut status = None;
    tty.until("unknown-session exit", |tty| {
        status = tty.child.try_wait().unwrap();
        status.is_some()
    });
    tty.read();

    assert!(!status.unwrap().success());
    let output = String::from_utf8_lossy(&tty.output);
    assert!(
        output.contains("UnknownSession") && output.contains("nosuch"),
        "{output:?}"
    );
    assert!(
        !output.contains("\x1b[?1049h"),
        "must not enter the alternate screen: {output:?}"
    );
    assert!(
        !tty.output.contains(&0x1b),
        "no terminal/keyboard mode sequences: {output:?}"
    );
    let after = modes(&tty.master);
    assert_eq!(
        after.c_lflag & !libc::PENDIN,
        tty.before.c_lflag & !libc::PENDIN
    );
    assert_eq!(after.c_iflag, tty.before.c_iflag);
    assert_eq!(after.c_oflag, tty.before.c_oflag);
    assert_eq!(after.c_cflag, tty.before.c_cflag);
    assert_eq!(after.c_cc, tty.before.c_cc);
    assert!(owner.alive());
    assert!(provider.finish().is_empty());
}

#[test]
fn attach_rejects_invalid_keys_before_creating_a_daemon_session() {
    let provider = Peer::start(vec![]);
    let root = fixture(&provider);
    let path = root.path().join("config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config
        .as_object_mut()
        .unwrap()
        .insert("keys".into(), json!({"ctrl+i": "stop"}));
    write(&path, config);

    let (owner, mut connection) = Owner::start(root.path());
    let mut tty = Pty::attach(root.path(), &owner.state, None);
    let mut status = None;
    tty.until("invalid-key exit", |tty| {
        status = tty.child.try_wait().unwrap();
        status.is_some()
    });
    tty.read();

    assert!(!status.unwrap().success());
    let output = String::from_utf8_lossy(&tty.output);
    assert!(
        output.contains("InvalidKey") && output.contains("ctrl+i"),
        "{output:?}"
    );
    assert!(
        !output.contains("\x1b[?1049h"),
        "must not enter the alternate screen: {output:?}"
    );

    // Confirm no session was created in the daemon.
    connection.send(&Up::Watch).unwrap();
    let briefs = loop {
        if let Ok(Down::Briefs { briefs }) = connection.events.recv_timeout(HANG) {
            break briefs;
        }
    };
    assert!(
        briefs.is_empty(),
        "attach created a session before validating keys: {briefs:?}"
    );

    assert!(provider.finish().is_empty());
}

#[test]
fn next_rejects_invalid_keys_before_connecting() {
    let provider = Peer::start(vec![]);
    let root = fixture(&provider);
    let path = root.path().join("config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config
        .as_object_mut()
        .unwrap()
        .insert("keys".into(), json!({"ctrl+i": "stop"}));
    write(&path, config);

    // No daemon is started: `next` must reject `keys` before trying to connect
    // or spawn a daemon.
    let state = root.path().join("daemon");
    let mut tty = Pty::command(root.path(), &state, "next", &[], &[]);
    let mut status = None;
    tty.until("invalid-key next exit", |tty| {
        status = tty.child.try_wait().unwrap();
        status.is_some()
    });
    tty.read();

    assert!(!status.unwrap().success());
    let output = String::from_utf8_lossy(&tty.output);
    assert!(
        output.contains("InvalidKey") && output.contains("ctrl+i"),
        "{output:?}"
    );
    assert!(
        !output.contains("\x1b[?1049h"),
        "must not enter the alternate screen: {output:?}"
    );
    assert!(
        !state.join("daemon.sock").exists(),
        "next must not connect or start a daemon before validating keys"
    );
    assert!(provider.finish().is_empty());
}

include!("sessions_tty.rs");

/// Attach is the screen a person is shown, so the session it makes is listed:
/// no marker, and no mark in `lh sessions`. A session nothing was sent to is
/// not listed yet, so the test sends a prompt and waits for its answer.
#[test]
fn a_session_attach_makes_is_listed_not_archived() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let root = fixture(&provider);
    let (owner, _connection) = Owner::start(root.path());
    let mut tty = Pty::attach(root.path(), &owner.state, None);
    let session = tty.session(&owner.state);
    tty.send(b"a prompt\r");
    tty.shown("finished");
    tty.finished(&owner.state, &session, 1);
    tty.quit();

    assert!(
        !owner
            .state
            .join("sessions")
            .join(&session)
            .join("archived")
            .exists(),
        "attach put its session away"
    );
    let state = owner.state.display().to_string();
    let mut command = crate::lh(root.path());
    command.args(["sessions", "--state-dir", state.as_str()]);
    let output = super::command::output(&mut command);
    lh_testkit::succeeded(&output);
    let said = String::from_utf8(output.stdout).unwrap();
    // The list shows an id's first six characters.
    let row = said
        .lines()
        .find(|line| line.contains(&session[..6]))
        .unwrap_or_else(|| panic!("{session} is not listed: {said}"));
    assert!(!row.contains("archived"), "{row}");
}

/// With no configuration a person is asked what to run on, and lh opens on it
/// with the file written. The key stays where it was.
#[test]
fn the_first_run_writes_the_chosen_provider_and_opens_a_session() {
    const KEY: &str = "synthetic-first-run-key";
    let root = tempdir();
    let state = root.path().join("daemon");
    let path = root.path().join("config/lh/config.yaml");
    let env = [("ANTHROPIC_API_KEY", ""), ("OPENROUTER_API_KEY", KEY)];

    let mut tty = Pty::command(root.path(), &state, "", &[], &env);
    tty.shown("1-3 [2]:");
    tty.shown("ANTHROPIC_API_KEY is not set");
    assert!(
        !path.exists() && !state.exists(),
        "written before an answer"
    );

    tty.send(b"\r");
    tty.session(&state);
    let written = fs::read_to_string(&path).unwrap();
    assert!(written.contains("\ndefault: openrouter\n"), "{written}");
    assert!(!written.contains(KEY) && !tty.screen.text().contains(KEY));
    tty.quit();

    // The next one has a file, and is asked nothing.
    let mut tty = Pty::command(root.path(), &state, "", &[], &env);
    tty.session(&state);
    assert!(!String::from_utf8_lossy(&tty.output).contains("1-3"));
    tty.quit();

    daemon::end(
        &state,
        lh_testkit::runtime_pid(&state.join("daemon.sock")).unwrap(),
    );
}

#[test]
fn a_first_run_without_the_key_says_which_and_writes_nothing() {
    let root = tempdir();
    let state = root.path().join("daemon");
    let env = [("ANTHROPIC_API_KEY", ""), ("OPENROUTER_API_KEY", "")];

    for (typed, code, said) in [
        (&b"1\r"[..], 1, "ANTHROPIC_API_KEY is not set. Get a key at"),
        (&b"\x04"[..], 1, "MissingConfiguration"),
    ] {
        let mut tty = Pty::command(root.path(), &state, "", &[], &env);
        tty.shown("1-3:");
        tty.send(typed);
        let mut status = None;
        tty.until("the first run to end", |tty| {
            status = tty.child.try_wait().unwrap();
            status.is_some()
        });
        tty.read();
        assert_eq!(status.unwrap().code(), Some(code));
        let output = String::from_utf8_lossy(&tty.output);
        assert!(output.contains(said), "{output}");
        assert!(!root.path().join("config").exists());
        assert!(!state.exists());
    }
}
