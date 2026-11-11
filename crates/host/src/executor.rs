//! Supervised children: an own process group, bounded capture, and group
//! cleanup. The leader is not reaped until group cleanup. Startup protection
//! keeps inherited descriptors out of these children.
pub mod inherited;

use crate::{
    cancel::{self, Flag},
    clock::Clock,
};
use lh_core::conversation::{
    self, CAPTURE_FAILED, CLEANUP_FAILED, SPAWN_FAILED, Status, ToolResult,
};
use lh_core::error::{Error, Fact, Result};
use std::{
    borrow::Cow,
    collections::VecDeque,
    ffi::{OsStr, OsString},
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    process::{Child, Command, ExitStatus, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

/// The environment lh started with, which every process it starts gets
/// whole: shell commands, MCP servers, and children alike. What it holds is
/// the user's to choose. Deliberately not Debug: values may be secret.
pub struct Variables {
    values: Vec<(OsString, OsString)>,
}
impl Variables {
    pub fn new(values: Vec<(OsString, OsString)>) -> Self {
        Self { values }
    }
    pub fn as_slice(&self) -> &[(OsString, OsString)] {
        &self.values
    }
    pub fn iter(&self) -> std::slice::Iter<'_, (OsString, OsString)> {
        self.values.iter()
    }
}

/// Variables each terminal sets for itself: two views of one environment
/// differ in them, so whether a process started for one serves the other
/// leaves them out. The shell, not `PWD`, says where commands run.
const VOLATILE: [&str; 5] = ["PWD", "OLDPWD", "TERM_SESSION_ID", "SHLVL", "_"];
pub fn volatile(name: &OsStr) -> bool {
    VOLATILE.iter().any(|volatile| name == *volatile)
}
impl Variables {
    /// Whether processes started with these variables serve `other`: the
    /// same variables but the volatile ones.
    pub fn serves(&self, other: &Self) -> bool {
        let steady = |values: &'_ [(OsString, OsString)]| {
            let values = values.iter().filter(|(name, _)| !volatile(name));
            values.cloned().collect::<Vec<_>>()
        };
        steady(&self.values) == steady(&other.values)
    }
}
impl PartialEq for Variables {
    fn eq(&self, other: &Self) -> bool {
        self.values == other.values
    }
}
impl Eq for Variables {}

#[cfg(test)]
use lh_core::argv::Argv;

use lh_core::tool::ShellCall;
/// What `load` names, opened for a call to read.
#[derive(Clone)]
pub struct Input {
    /// As the call gave it: a name, a number, or `MOUNT/PATH`.
    pub name: String,
    pub bytes: u64,
    pub file: Arc<File>,
}
/// Runs `call` through its shell, in `/`, with only `variables`: the shell
/// alone says where. Stdout and stderr go to `sink`, and
/// about `keep` bytes from their start and end stay in memory. With
/// `call.view`, stdout goes to `file` instead, up to `FILE_LIMIT`. Stdin is
/// `stdin`, the input's own file, so a command that reads none of it, or
/// stops early, is never waited on.
pub fn execute(
    (call, stdin): (&ShellCall, Option<&File>),
    variables: &[(OsString, OsString)],
    sink: &mut dyn Write,
    file: &mut Vec<u8>,
    (limit, keep): (usize, usize),
    flag: &Flag,
    clock: &Clock,
) -> Result<Run> {
    let mut command = Command::new(&call.shell.program);
    command
        .args(&call.shell.args)
        .arg(call.command.as_deref().expect("process command"))
        .current_dir("/")
        .env_clear()
        .envs(variables.iter().cloned());
    let command = (command, stdin.map(File::try_clone).transpose()?);
    let timeout = Duration::from_secs(call.timeout.into());
    let streams = match call.view {
        true => Streams::Apart(file, lh_core::media::FILE_LIMIT),
        false => Streams::Merged,
    };
    let mut run = supervise(command, streams, sink, (limit, keep), timeout, flag, clock)?;
    // The system's reason names no program, so a shell it could not start is
    // named here, with the command that changes it.
    if run.error == Some(SPAWN_FAILED) {
        let program = &call.shell.program;
        let shell = |reason: String| {
            format!(
                "{}: {reason} (the session's shell; /shell changes it)",
                program.display()
            )
        };
        run.spawn_error = run.spawn_error.map(shell);
    }
    Ok(run)
}

/// Where a supervised command's output goes.
pub enum Streams<'a> {
    /// Stdout and stderr together, as the text.
    Merged,
    /// Stdout as the text; stderr as the command has it.
    Stdout,
    /// Stderr as the text; stdout discarded.
    Stderr,
    /// Stderr as the text; stdout into the `Vec`, up to the limit.
    Apart(&'a mut Vec<u8>, usize),
}

/// Runs `command` in its own process group, with `stdin` if given, else an
/// empty one, and copies at most `limit` bytes of its text (see `Streams`)
/// to `sink`, keeping the first quarter of `keep` and the last of the rest.
/// The group is stopped when the leader exits, after `timeout`, or on
/// `flag`.
pub fn supervise(
    (mut command, stdin): (Command, Option<File>),
    streams: Streams<'_>,
    sink: &mut dyn Write,
    (limit, keep): (usize, usize),
    timeout: Duration,
    flag: &Flag,
    clock: &Clock,
) -> Result<Run> {
    cancel::check(flag)?;
    let (input, output) = UnixStream::pair()?;
    input.set_nonblocking(true)?;
    let mut capture = Capture {
        text: Stream::new(input, sink, Output::new(limit, keep), "OutputLimit"),
        file: None,
        exit: None,
        clock,
    };
    match streams {
        Streams::Merged => {
            command.stderr(Stdio::from(OwnedFd::from(output.try_clone()?)));
            command.stdout(Stdio::from(OwnedFd::from(output)));
        }
        Streams::Stdout => {
            command.stdout(Stdio::from(OwnedFd::from(output)));
        }
        Streams::Stderr => {
            command.stderr(Stdio::from(OwnedFd::from(output)));
            command.stdout(Stdio::null());
        }
        Streams::Apart(file, most) => {
            let (input, stdout) = UnixStream::pair()?;
            input.set_nonblocking(true)?;
            command.stderr(Stdio::from(OwnedFd::from(output)));
            command.stdout(Stdio::from(OwnedFd::from(stdout)));
            let output = Output::new(most, 0);
            capture.file = Some(Stream::new(input, file, output, "FileLimit"));
        }
    }
    command.stdin(stdin.map_or_else(Stdio::null, Stdio::from));
    command.process_group(0);
    // Timed from before the spawn: a command can move a test clock at once.
    let started = clock.now();
    let child = command.spawn();
    // The command keeps its copies of the pipes; EOF needs them closed.
    drop(command);
    let child = match child {
        Ok(child) => child,
        Err(error) => {
            let mut run = capture.end((Status::Failed, Some(SPAWN_FAILED)), None);
            run.spawn_error = Some(error.to_string());
            return Ok(run);
        }
    };
    let mut child = OwnedChild(Some(child));
    capture.exit = exit_signal(child.pid());
    let mut end = capture.watch(child.pid(), started + timeout, flag);
    let exit = child.stop(&mut capture, &mut end)?;
    let escaped = capture.drain(&mut end);
    let mut run = capture.end(end, Some(exit));
    run.escaped = escaped;
    run.elapsed_ms = clock
        .since(started)
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX);
    Ok(run)
}
/// The whole stdout of `command`, its stderr discarded: at most `limit`
/// bytes, and exit 0 within `timeout`; else `failed`, with the exit code.
pub fn output(
    mut command: Command,
    (limit, timeout): (usize, Duration),
    failed: &'static str,
    flag: &Flag,
    clock: &Clock,
) -> Result<Vec<u8>> {
    command.stderr(Stdio::null());
    let (stdout, sink) = (Streams::Stdout, &mut std::io::sink());
    let run = supervise(
        (command, None),
        stdout,
        sink,
        (limit, limit),
        timeout,
        flag,
        clock,
    )?;
    cancel::check(flag)?;
    match run.exit {
        Some(exit) if run.status == Status::Exited && exit.success() => {}
        exit => return Err(exit_error(failed, exit)),
    }
    run.whole().ok_or(Error::new(failed))
}
/// `failed`, with the exit code when there is one.
pub fn exit_error(failed: &'static str, exit: Option<ExitStatus>) -> Error {
    match exit.and_then(|exit| exit.code()) {
        Some(code) => Error::new(failed).with(Fact::Detail("exit", code.to_string())),
        None => Error::new(failed),
    }
}

/// Save a non-streaming tool's bytes with exactly the command capture limit
/// and truncation policy. The file was opened before the effect was issued.
pub fn capture(
    sink: &mut dyn Write,
    ended: (Status, Option<&'static str>, Option<ExitStatus>),
    bytes: &[u8],
    keep: usize,
) -> Result<Run> {
    let limit = conversation::OUTPUT_LIMIT;
    sink.write_all(&bytes[..bytes.len().min(limit)])
        .map_err(|_| Error::new(CAPTURE_FAILED))?;
    Ok(Run::of(ended, bytes, (limit, keep)))
}
/// A direct read uses the command's capture and media limits without a process.
/// Check the bound on each read, not metadata: the source may grow meanwhile.
pub fn read(
    input: &File,
    sink: &mut dyn Write,
    stdout: &mut Vec<u8>,
    view: bool,
    keep: usize,
    flag: &Flag,
) -> Result<Run> {
    read_output(
        input,
        sink,
        stdout,
        view,
        (
            [conversation::OUTPUT_LIMIT, lh_core::media::FILE_LIMIT],
            keep,
        ),
        flag,
    )
}
fn read_output(
    mut input: impl Read,
    sink: &mut dyn Write,
    stdout: &mut Vec<u8>,
    view: bool,
    (limits, keep): ([usize; 2], usize),
    flag: &Flag,
) -> Result<Run> {
    let limit = limits[usize::from(view)];
    let mut output = Output::new(limit, if view { 0 } else { keep });
    let mut error = None;
    let mut bytes = [0; 65536];
    loop {
        cancel::check(flag)?;
        let count = input.read(&mut bytes)?;
        if count == 0 {
            break;
        }
        let fits = &bytes[..count.min(output.room())];
        if view {
            stdout.extend_from_slice(fits);
        } else {
            sink.write_all(fits)
                .map_err(|_| Error::new(CAPTURE_FAILED))?;
        }
        output.add(fits);
        if fits.len() != count {
            error = Some(if view { "FileLimit" } else { "OutputLimit" });
            break;
        }
    }
    let status = if error.is_some() {
        Status::Limit
    } else {
        Status::Exited
    };
    if view {
        output = Output::new(conversation::OUTPUT_LIMIT, keep);
    }
    Ok(Run {
        status,
        error,
        exit: Some(ExitStatus::from_raw(0)),
        total: output.total,
        lines: output.lines,
        head: output.head,
        tail: output.tail.into(),
        elapsed_ms: 0,
        spawn_error: None,
        escaped: false,
    })
}
/// Existence of a previously reserved output, not evidence of issuance.
pub fn saved(dir: &crate::file::Directory, number: usize) -> Option<String> {
    let name = conversation::artifact(number);
    dir.file(&name, crate::file::Open::Read).ok()?;
    Some(name)
}
/// The one failed-output envelope for shell, MCP and child effects.
pub fn output_failed(
    dir: &crate::file::Directory,
    number: usize,
    id: String,
    error: Error,
) -> (conversation::Message, Option<Error>) {
    let result = ToolResult {
        artifact: saved(dir, number),
        error: Some(error.name().into()),
        ..ToolResult::new(Status::Failed)
    };
    let text = result.headline();
    (conversation::Message::tool(id, result, text), Some(error))
}
/// What a supervised child did, and the start and end of its output.
pub struct Run {
    pub status: Status,
    /// The cause of `limit` or `failed`.
    pub error: Option<&'static str>,
    pub exit: Option<ExitStatus>,
    pub total: usize,
    /// Newlines in all the output.
    pub lines: usize,
    /// How long the call took, set once it ends.
    pub elapsed_ms: u64,
    pub head: Vec<u8>,
    pub tail: Vec<u8>,
    /// Why the shell did not start, as the system says it.
    pub spawn_error: Option<String>,
    /// A process that left the group still held the output when the call
    /// ended.
    pub escaped: bool,
}
impl Run {
    /// The output as kept, when none was left out.
    pub fn whole(self) -> Option<Vec<u8>> {
        let whole = self.head.len() + self.tail.len() == self.total;
        whole.then(|| [self.head, self.tail].concat())
    }
    /// A run that ended as `status` with `bytes` as its whole output, kept
    /// as `supervise` keeps it: at most `limit` bytes, about `keep` of them
    /// in memory.
    pub fn of(
        (status, error, exit): (Status, Option<&'static str>, Option<ExitStatus>),
        bytes: &[u8],
        (limit, keep): (usize, usize),
    ) -> Self {
        let mut output = Output::new(limit, keep);
        output.add(&bytes[..bytes.len().min(limit)]);
        let (status, error) = match bytes.len() > limit {
            true => (Status::Limit, Some("OutputLimit")),
            false => (status, error),
        };
        Run {
            status,
            error,
            exit,
            total: output.total,
            lines: output.lines,
            elapsed_ms: 0,
            head: output.head,
            tail: output.tail.into(),
            spawn_error: None,
            escaped: false,
        }
    }
    /// The result and the text the model reads: what happened, notes (`note`
    /// last), a blank line, then the output, cut in the middle if it is long.
    /// The output is stored as output `number`; with `store`, the name the
    /// call gave, the model reads its size instead of the output. A timeout
    /// names `timeout`, the call's limit.
    pub fn report(
        mut self,
        (store, timeout): (Option<&str>, u32),
        number: usize,
        note: Option<&str>,
    ) -> (ToolResult, String) {
        let count = |count: usize, word: &str| match count {
            1 => format!("1 {word}"),
            _ => format!("{count} {word}s"),
        };
        let saved = store.map(|name| {
            let (bytes, lines) = (count(self.total, "byte"), count(self.lines, "line"));
            format!("stored as {name:?}: {bytes}, {lines}")
        });
        if saved.is_some() {
            (self.head, self.tail) = (Vec::new(), Vec::new());
        }
        let mut gap = String::new();
        if saved.is_none() && self.head.len() + self.tail.len() < self.total {
            // Cut at line ends if one is near, else between characters.
            let near = self.head.len().saturating_sub(CUT_SEARCH);
            let end = match self.head[near..].iter().rposition(|&b| b == b'\n') {
                Some(at) => near + at + 1,
                None => whole_chars(&self.head),
            };
            self.head.truncate(end);
            let near = self.tail.len().min(CUT_SEARCH);
            let start = match self.tail[..near].iter().position(|&b| b == b'\n') {
                Some(at) => at + 1,
                None => self
                    .tail
                    .iter()
                    .take(3)
                    .take_while(|&&b| b & 0xc0 == 0x80)
                    .count(),
            };
            self.tail.drain(..start);
            let newlines = |bytes: &[u8]| bytes.iter().filter(|&&b| b == b'\n').count();
            let lines = self.lines - newlines(&self.head) - newlines(&self.tail);
            let bytes = self.total - self.head.len() - self.tail.len();
            let omitted = match lines {
                0 => format!("{bytes} bytes"),
                1 => "1 line".into(),
                _ => format!("{lines} lines"),
            };
            let newline = if self.head.ends_with(b"\n") || self.head.is_empty() {
                ""
            } else {
                "\n"
            };
            // Past the limit, only its first bytes were stored.
            let stored = match (self.status, self.total % (1 << 20)) {
                (Status::Limit, 0) => format!("its first {} MiB", self.total >> 20),
                (Status::Limit, _) => format!("its first {} bytes", self.total),
                _ => "the whole output".into(),
            };
            gap = format!("{newline}[{omitted} omitted; load \"{number}\" for {stored}]\n");
        }
        // Output that fits is decoded whole: the split between head and tail
        // may fall inside a character.
        let (head, tail) = if gap.is_empty() {
            ([self.head, self.tail].concat(), Vec::new())
        } else {
            (self.head, self.tail)
        };
        let (head, tail) = (
            String::from_utf8_lossy(&head),
            String::from_utf8_lossy(&tail),
        );
        let lossy = matches!(head, Cow::Owned(_)) || matches!(tail, Cow::Owned(_));
        let result = ToolResult {
            exit_code: self.exit.and_then(|e| e.code()),
            signal: self.exit.and_then(|e| e.signal()),
            output_bytes: self.total,
            elapsed_ms: Some(self.elapsed_ms),
            artifact: Some(lh_core::conversation::artifact(number)),
            error: self.error.map(Into::into),
            ..ToolResult::new(self.status)
        };
        let mut text = result.headline();
        match (self.status, self.error) {
            (Status::Timeout, _) => {
                let most = conversation::TIMEOUT_LIMIT;
                text += &format!("\ntime limit {timeout}s; timeout can be up to {most}");
            }
            (_, Some(SPAWN_FAILED)) => {
                if let Some(error) = &self.spawn_error {
                    text += &format!("\n{error}");
                }
            }
            _ => {}
        }
        if lossy {
            text +=
                &format!("\nnot UTF-8: shown with U+FFFD; load \"{number}\" for the exact bytes");
        }
        if let Some(saved) = saved {
            text = text + "\n" + &saved;
        }
        if self.escaped {
            text += "\na process that left the group still holds the output; it was left running";
        }
        if let Some(note) = note {
            text = text + "\n" + note;
        }
        let output = head + gap.as_str() + tail;
        if !output.is_empty() {
            text += "\n\n";
            text += &output;
        }
        (result, text)
    }
}
/// How far from a cut to look for a line end.
const CUT_SEARCH: usize = 1024;
/// The length of `bytes` without a character its end cuts short.
fn whole_chars(bytes: &[u8]) -> usize {
    let len = bytes.len();
    for back in 1..=len.min(4) {
        let byte = bytes[len - back];
        if byte & 0xc0 != 0x80 {
            let size = match byte {
                0xf0.. => 4,
                0xe0.. => 3,
                0xc0.. => 2,
                _ => 1,
            };
            return if size > back { len - back } else { len };
        }
    }
    len
}

/// The output so far: its size, its lines, and its first and last bytes.
struct Output {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    /// The most bytes `head` and `tail` hold.
    keep: (usize, usize),
    total: usize,
    lines: usize,
    limit: usize,
}
impl Output {
    /// At most `limit` bytes, keeping the first quarter of `keep` and the
    /// last of the rest.
    fn new(limit: usize, keep: usize) -> Self {
        Self {
            head: Vec::with_capacity(keep / 4),
            tail: VecDeque::with_capacity(keep - keep / 4),
            keep: (keep / 4, keep - keep / 4),
            total: 0,
            lines: 0,
            limit,
        }
    }
    /// How many more bytes the limit lets in.
    fn room(&self) -> usize {
        self.limit - self.total
    }
    fn add(&mut self, bytes: &[u8]) {
        assert!(bytes.len() <= self.room());
        self.total += bytes.len();
        self.lines += bytes.iter().filter(|&&b| b == b'\n').count();
        let room = self.keep.0 - self.head.len();
        let (head, rest) = bytes.split_at(room.min(bytes.len()));
        self.head.extend_from_slice(head);
        let tail = self.keep.1;
        let discard = (self.tail.len() + rest.len()).saturating_sub(tail);
        self.tail.drain(..discard.min(self.tail.len()));
        self.tail.extend(&rest[rest.len().saturating_sub(tail)..]);
    }
}

/// One pipe from the child, copied to its sink.
struct Stream<'a> {
    input: UnixStream,
    sink: &'a mut dyn Write,
    output: Output,
    eof: bool,
    /// The error once the output passes its limit.
    full: &'static str,
}
impl<'a> Stream<'a> {
    fn new(input: UnixStream, sink: &'a mut dyn Write, output: Output, full: &'static str) -> Self {
        Self {
            input,
            sink,
            output,
            eof: false,
            full,
        }
    }
    /// Reads until the pipe is empty, it ends, or a megabyte has come in, so
    /// an output flood cannot starve cancellation or deadlines. Returns
    /// whether anything happened.
    fn tick(&mut self) -> Result<bool> {
        // An ended pipe moves nothing: counting it would spin until the exit.
        if self.eof {
            return Ok(false);
        }
        let mut bytes = [0u8; 65536];
        let mut read = 0;
        let mut attempts = 0;
        while !self.eof && read < 1 << 20 && attempts < 64 {
            attempts += 1;
            match self.input.read(&mut bytes) {
                Ok(0) => self.eof = true,
                Ok(count) => {
                    read += count;
                    let fits = &bytes[..count.min(self.output.room())];
                    self.sink.write_all(fits)?;
                    self.output.add(fits);
                    if fits.len() != count {
                        return Err(Error::new(self.full));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(read > 0),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(true)
    }
}

/// The pipes of one child: the text the model reads, and with `view` the file.
struct Capture<'a> {
    text: Stream<'a>,
    file: Option<Stream<'a>>,
    /// Readable once the leader exits; taken when it was.
    exit: Option<UnixStream>,
    clock: &'a Clock,
}
impl<'a> Capture<'a> {
    fn streams(&mut self) -> impl Iterator<Item = &mut Stream<'a>> {
        std::iter::once(&mut self.text).chain(&mut self.file)
    }
    fn eof(&self) -> bool {
        self.text.eof && self.file.as_ref().is_none_or(|s| s.eof)
    }
    /// One tick; if nothing happened, waits for a pipe or the leader's
    /// exit, at most a `TICK`, so the flag and the deadline are looked at.
    fn poll(&mut self) -> Result<bool> {
        let mut moved = false;
        for stream in self.streams() {
            moved |= stream.tick()?;
        }
        if !moved {
            let mut fds = self.waiting();
            let exit = self.exit.as_ref().map(AsRawFd::as_raw_fd);
            fds.extend(exit.map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            }));
            let tick = TICK.as_millis() as libc::c_int;
            // SAFETY: `fds` is a live array of `fds.len()` entries for the call.
            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, tick) };
            // An exit is news once: it stays readable.
            if exit.is_some() && fds.last().is_some_and(|fd| fd.revents != 0) {
                self.exit = None;
            }
        }
        Ok(moved)
    }
    /// The pipes a quiet tick waits on: those not yet ended. An ended pipe is
    /// always readable, so waiting on it would return at once and spin until
    /// the command exits.
    fn waiting(&mut self) -> Vec<libc::pollfd> {
        (self.streams())
            .filter(|s| !s.eof)
            .map(|s| libc::pollfd {
                fd: s.input.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect()
    }
    /// Reads output until the leader exits, the capture fails, the flag is
    /// set, or the deadline passes. Returns the end that says which.
    fn watch(&mut self, pid: libc::pid_t, deadline: Instant, flag: &Flag) -> End {
        loop {
            if let Err(error) = self.poll() {
                return failed(&error);
            }
            if cancel::check(flag).is_err() {
                return (Status::Cancelled, None);
            }
            match exited(pid) {
                Ok(true) => return EXITED,
                Ok(false) => {}
                Err(_) => return CLEANUP,
            }
            if self.clock.now() >= deadline {
                return (Status::Timeout, None);
            }
        }
    }
    /// Reads what the group left in the pipe, for at most a second. Returns
    /// whether the pipe is still open: the group is gone, so a process that
    /// left it, such as `ssh -f`, holds it, and is left running.
    fn drain(&mut self, end: &mut End) -> bool {
        let clock = self.clock;
        let mut budget = CleanupBudget::new(clock, Duration::from_secs(1));
        while !self.eof() {
            let Some(polled) = budget.poll(clock, || self.poll()) else {
                break;
            };
            if let Err(error) = polled {
                if *end == EXITED {
                    *end = failed(&error);
                }
                return false;
            }
        }
        !self.eof()
    }
    fn end(mut self, mut end: End, exit: Option<ExitStatus>) -> Run {
        if self.streams().any(|s| s.sink.flush().is_err()) {
            end = (Status::Failed, Some(CAPTURE_FAILED));
        }
        if end == EXITED && exit.and_then(|e| e.signal()).is_some() {
            end = (Status::Signaled, None);
        }
        let output = self.text.output;
        Run {
            status: end.0,
            error: end.1,
            exit,
            total: output.total,
            lines: output.lines,
            elapsed_ms: 0,
            head: output.head,
            tail: output.tail.into(),
            spawn_error: None,
            escaped: false,
        }
    }
}
/// Cleanup has two independent bounds. Productive polls and poll errors consume
/// steps too; a frozen injected clock cannot make teardown infinite. Allow 64
/// productive polls per nominal tick rather than shortening a real drain to 20
/// immediately-ready polls. This is not an execution/turn attempt limit.
struct CleanupBudget {
    until: Instant,
    left: usize,
    quiet: usize,
}
impl CleanupBudget {
    fn new(clock: &Clock, duration: Duration) -> Self {
        let ticks = duration.as_millis().div_ceil(TICK.as_millis()) as usize;
        Self {
            until: clock.now() + duration,
            left: ticks * 64,
            quiet: ticks,
        }
    }
    /// Both ready polls (including errors) and quiet waits spend finite
    /// independent allowances. A quiet frozen drain costs at most its 20
    /// nominal waits, not 1,280 * 50ms. Productive draining keeps headroom.
    fn poll(&mut self, clock: &Clock, poll: impl FnOnce() -> Result<bool>) -> Option<Result<bool>> {
        if self.left == 0 || self.quiet == 0 || clock.now() >= self.until {
            return None;
        }
        self.left -= 1;
        let result = poll();
        if matches!(result, Ok(false)) {
            self.quiet -= 1;
        }
        Some(result)
    }
}
struct OwnedChild(Option<Child>);
impl OwnedChild {
    fn pid(&self) -> libc::pid_t {
        self.0.as_ref().unwrap().id() as libc::pid_t
    }
    /// TERM the group, CONT it so a stopped process sees the TERM, keep
    /// reading during a grace period that ends early once the leader exited
    /// and the output closed, KILL the group and exact leader, then reap it.
    fn stop(&mut self, capture: &mut Capture<'_>, end: &mut End) -> Result<ExitStatus> {
        let pid = self.pid();
        if (signal_group(pid, libc::SIGTERM).and_then(|()| signal_group(pid, libc::SIGCONT)))
            .is_err()
        {
            *end = CLEANUP;
        }
        // Drain during grace so a full output pipe does not prevent graceful exit.
        let mut grace = CleanupBudget::new(capture.clock, Duration::from_millis(200));
        let clock = capture.clock;
        while !(capture.eof() && exited(self.pid()).unwrap_or(false)) {
            let Some(polled) = grace.poll(clock, || capture.poll()) else {
                break;
            };
            if let Err(error) = polled
                && *end == EXITED
            {
                *end = failed(&error);
            }
        }
        if signal_group(self.pid(), libc::SIGKILL).is_err() {
            *end = CLEANUP;
        }
        // The leader may have left its original group. ESRCH for that group
        // does not mean the exact, still-unreaped child exited.
        let child = self.0.as_mut().unwrap();
        let _ = child.kill();
        let exit = child.wait()?;
        self.0.take();
        Ok(exit)
    }
}
impl Drop for OwnedChild {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            // SAFETY: fallback cleanup before reap, including unwinding; never signal a recycled PID.
            unsafe {
                libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
/// The longest a quiet supervisor waits before it looks at the flag and the
/// deadline again.
const TICK: Duration = Duration::from_millis(50);
/// A socket that turns readable when child `pid` exits, or is reaped: a
/// thread waits for the exit, without reaping, and then closes its end.
fn exit_signal(pid: libc::pid_t) -> Option<UnixStream> {
    let (exit, signal) = UnixStream::pair().ok()?;
    let waiter = move || {
        // SAFETY: zero-initialized siginfo storage and an exact owned child ID;
        // WNOWAIT leaves the reaping to the supervisor.
        while unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        } != 0
            && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
        {}
        drop(signal);
    };
    thread::Builder::new()
        .name("exit".into())
        .spawn(waiter)
        .ok()?;
    Some(exit)
}
/// Whether child `pid` exited, without reaping it.
pub fn exited(pid: libc::pid_t) -> Result<bool> {
    loop {
        // SAFETY: zero-initialized siginfo storage and an exact owned child ID.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            if libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            ) == 0
            {
                // macOS also reports a stopped child here.
                let gone = [libc::CLD_EXITED, libc::CLD_KILLED, libc::CLD_DUMPED];
                return Ok(info.si_pid() == pid && gone.contains(&info.si_code));
            }
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error.into());
        }
    }
}
fn signal_group(pid: libc::pid_t, signal: i32) -> Result<()> {
    // SAFETY: unreaped leader reserves this owned process-group identity.
    if unsafe { libc::kill(-pid, signal) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    if error.raw_os_error() == Some(libc::EPERM) && only_zombies(pid) {
        return Ok(());
    }
    Err(error.into())
}
/// Darwin returns EPERM for a group of only zombies, such as an exited leader
/// and a child its init has yet to reap. A live member's error stands.
#[cfg(target_os = "macos")]
fn only_zombies(pid: libc::pid_t) -> bool {
    let mut pids = [0i32; 1024];
    // SAFETY: libproc PROC_PGRP_ONLY is 2; buffer is writable and length is in bytes.
    let bytes = unsafe {
        libc::proc_listpids(
            2,
            pid as u32,
            pids.as_mut_ptr().cast(),
            std::mem::size_of_val(&pids) as i32,
        )
    };
    bytes > 0
        && (bytes as usize) < std::mem::size_of_val(&pids)
        && pids[..bytes as usize / 4]
            .iter()
            .all(|&p| p == 0 || zombie(p))
}
/// Whether `pid` is a zombie, or gone.
#[cfg(target_os = "macos")]
fn zombie(pid: libc::pid_t) -> bool {
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: zeroed plain-data storage of exactly `size` bytes.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let read = libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size);
        if read == size {
            info.pbi_status == libc::SZOMB
        } else {
            std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        }
    }
}

/// How a run ended: the status, and the cause of `limit` or `failed`.
type End = (Status, Option<&'static str>);
const EXITED: End = (Status::Exited, None);
const CLEANUP: End = (Status::Failed, Some(CLEANUP_FAILED));
fn failed(error: &Error) -> End {
    match error.name() {
        name @ ("OutputLimit" | "FileLimit") => (Status::Limit, Some(name)),
        _ => (Status::Failed, Some(CAPTURE_FAILED)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_testkit::{Rng, fuzz};

    #[test]
    fn direct_reads_bound_actual_bytes_and_share_the_capture_report() {
        let flag = Flag::new(false);
        for view in [false, true] {
            for size in [31, 32, 33] {
                let bytes = vec![b'x'; size];
                let (mut sink, mut stdout) = (Vec::new(), Vec::new());
                let run = read_output(
                    bytes.as_slice(),
                    &mut sink,
                    &mut stdout,
                    view,
                    ([32, 32], 16),
                    &flag,
                )
                .unwrap();
                assert_eq!(
                    run.status,
                    if size > 32 {
                        Status::Limit
                    } else {
                        Status::Exited
                    }
                );
                assert_eq!(
                    run.error,
                    (size > 32).then_some(if view { "FileLimit" } else { "OutputLimit" })
                );
                assert_eq!(if view { stdout.len() } else { sink.len() }, size.min(32));
                assert!(if view {
                    sink.is_empty()
                } else {
                    stdout.is_empty()
                });
                let (_, text) = run.report((None, 60), 0, None);
                if !view {
                    assert!(text.contains("omitted; load \"0\""));
                }
            }
        }
        let stopped = Flag::new(true);
        assert_eq!(
            read_output(
                &b"x"[..],
                &mut Vec::new(),
                &mut Vec::new(),
                false,
                ([32, 32], 16),
                &stopped
            )
            .err()
            .unwrap()
            .name(),
            "Cancelled"
        );
    }

    #[test]
    fn direct_read_selects_text_or_media_bound_before_capture() {
        let flag = Flag::new(false);
        for view in [false, true] {
            let (mut sink, mut stdout) = (Vec::new(), Vec::new());
            // The public read path supplies the real limits; this same helper
            // selects between smaller limits without a multi-MiB allocation.
            let run = read_output(
                &[b'x'; 24][..],
                &mut sink,
                &mut stdout,
                view,
                ([16, 32], 8),
                &flag,
            )
            .unwrap();
            if view {
                assert_eq!(run.status, Status::Exited);
                assert_eq!(stdout.len(), 24);
                assert!(sink.is_empty());
            } else {
                assert_eq!(run.status, Status::Limit);
                assert_eq!(run.error, Some("OutputLimit"));
                assert_eq!(sink.len(), 16);
                assert!(stdout.is_empty());
            }
        }
    }

    /// A call running `true` through `program -c`.
    fn shell_call(program: &str) -> ShellCall {
        ShellCall {
            tool_call_id: "c".into(),
            command: Some("true".into()),
            shell: vec![program.into(), "-c".into()].try_into().unwrap(),
            timeout: 1,
            view: false,
            load: None,
            store: None,
        }
    }

    /// A command may close its pipes and run on: the ended pipe is news once,
    /// then moves nothing and is not waited on, so the capture waits on the
    /// open one, or on its 5 ms tick, instead of spinning.
    #[test]
    fn an_ended_pipe_is_neither_moved_nor_waited_on() {
        let (open, _writer) = UnixStream::pair().unwrap();
        let (ended, closed) = UnixStream::pair().unwrap();
        // Shut down, not dropped: a child another test forks meanwhile may
        // inherit the descriptor, but never the socket's ended state.
        closed.shutdown(std::net::Shutdown::Write).unwrap();
        for pipe in [&open, &ended] {
            pipe.set_nonblocking(true).unwrap();
        }
        let open_fd = open.as_raw_fd();
        let (mut text, mut file) = (Vec::new(), Vec::new());
        let clock = Clock::test(None);
        let mut capture = Capture {
            text: Stream::new(open, &mut text, Output::new(64, 64), "OutputLimit"),
            file: Some(Stream::new(
                ended,
                &mut file,
                Output::new(64, 64),
                "FileLimit",
            )),
            exit: None,
            clock: &clock,
        };
        let ended = capture.file.as_mut().unwrap();
        assert!(ended.tick().unwrap(), "its end is news once");
        assert!(!ended.tick().unwrap(), "then it moves nothing");
        assert!(
            !capture.text.tick().unwrap(),
            "the open pipe has nothing yet"
        );
        let waiting: Vec<_> = capture.waiting().iter().map(|fd| fd.fd).collect();
        assert_eq!(waiting, [open_fd]);
    }

    /// Random output: lines of text in several scripts, some long, and with
    /// `damaged`, stray bytes.
    fn output(rng: &mut Rng, damaged: bool) -> Vec<u8> {
        let long = "a".repeat(1500);
        let pieces = ["a", "xy z", "é", "€", "😀", "\n", "\n\n", &long];
        let most = *rng.pick(&[0, 3, 50, 400]);
        let mut bytes = Vec::new();
        for _ in 0..rng.range(0..=most) {
            bytes.extend_from_slice(rng.pick(&pieces).as_bytes());
        }
        if damaged { rng.mutate(&bytes) } else { bytes }
    }
    fn keep(rng: &mut Rng) -> usize {
        *rng.pick(&[0, 1, 2, 5, 9, 40, 400, 6000]) + rng.below(4)
    }
    fn newlines(bytes: &[u8]) -> usize {
        bytes.iter().filter(|&&b| b == b'\n').count()
    }

    #[test]
    fn persisted_argv_is_an_array_and_never_changes_program_bytes() {
        use std::{os::unix::ffi::OsStringExt, path::PathBuf};
        for words in [vec!["ssh", "-T", "box", "--"], vec!["/bin/sh", "-c", ""]] {
            let argv: Argv = words
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .try_into()
                .unwrap();
            let encoded = serde_json::to_value(&argv).unwrap();
            assert_eq!(encoded, serde_json::json!(words));
            assert_eq!(serde_json::from_value::<Argv>(encoded).unwrap(), argv);
        }
        let argv = |program: PathBuf, args: &[&str]| {
            let args = args.iter().map(|arg| arg.to_string()).collect();
            Argv { program, args }
        };
        for argv in [
            argv(PathBuf::new(), &[]),
            argv("bad\0program".into(), &[]),
            argv("sh".into(), &["bad\0arg"]),
            argv(OsString::from_vec(b"/bad/\xff".to_vec()).into(), &[]),
        ] {
            assert_eq!(argv.validate().unwrap_err().name(), "InvalidArgv");
            let error = serde_json::to_value(&argv).unwrap_err().to_string();
            assert!(error.contains("InvalidArgv"), "{error}");
        }
    }

    #[test]
    fn output_keeps_its_start_and_end_and_stops_at_the_limit() {
        fuzz!(1000, |rng| {
            let damaged = rng.chance(30);
            let bytes = output(rng, damaged);
            let keep = keep(rng);
            let limit = match rng.chance(30) {
                true => rng.below(bytes.len() + 1),
                false => usize::MAX,
            };
            let mut output = Output::new(limit, keep);
            let mut seen = 0;
            for piece in rng.split(&bytes, 8192) {
                let fits = piece.len().min(output.room());
                output.add(&piece[..fits]);
                seen += fits;
                let all = &bytes[..seen];
                let head = seen.min(keep / 4);
                let tail = (seen - head).min(keep - keep / 4);
                assert_eq!(output.head, &all[..head]);
                assert!(output.tail.iter().eq(&all[seen - tail..]));
                assert_eq!((output.total, output.lines), (seen, newlines(all)));
                if fits < piece.len() {
                    break;
                }
            }
            assert_eq!(seen, bytes.len().min(limit));
        });
    }

    #[test]
    fn another_terminal_with_the_same_variables_is_served_by_the_same_processes() {
        let terminal = |pwd: &str, session: &str, path: &str| {
            let values = [("PWD", pwd), ("TERM_SESSION_ID", session), ("SHLVL", "2")]
                .into_iter()
                .chain([("_", "/usr/bin/lh"), ("OLDPWD", pwd), ("PATH", path)]);
            let values = values
                .map(|(name, value)| (name.into(), value.into()))
                .collect();
            Variables::new(values)
        };
        let first = terminal("/work", "w1", "/bin");
        assert!(first.serves(&terminal("/other", "w2", "/bin")));
        assert!(!first.serves(&terminal("/work", "w1", "/usr/bin")));
    }

    #[test]
    fn past_the_limit_the_gap_says_only_the_first_bytes_are_stored() {
        let ended = (Status::Exited, None, None);
        let report = |bytes: &[u8], limit| {
            let run = Run::of(ended, bytes, (limit, 1024));
            assert_eq!(run.status, Status::Limit);
            run.report((None, 1), 4, None).1
        };
        for (bytes, limit, saved) in [(3 << 20, 2 << 20, "2 MiB"), (5000, 4000, "4000 bytes")] {
            let text = report(&vec![b'x'; bytes], limit);
            let gap = format!("omitted; load \"4\" for its first {saved}]");
            assert!(text.contains(&gap), "{text}");
        }
    }

    #[test]
    fn a_shell_the_system_lacks_fails_the_call_and_names_the_setting() {
        let flag = Flag::new(false);
        let clock = Clock::test(None);
        let run = |call: &ShellCall| {
            let mut file = Vec::new();
            execute(
                (call, None),
                &[],
                &mut std::io::sink(),
                &mut file,
                (64 * 1024, 64 * 1024),
                &flag,
                &clock,
            )
            .unwrap()
        };
        // A program no system has fails here, not as the config loads: the
        // call that needed it is the one that reports it.
        let missing = run(&shell_call("/nonexistent/bash"));
        assert_eq!(missing.error, Some(SPAWN_FAILED));
        let (result, text) = missing.report((None, 1), 0, None);
        assert_eq!(result.status, Status::Failed);
        assert!(text.contains("/nonexistent/bash"), "{text}");
        assert!(
            text.contains("the session's shell; /shell changes it"),
            "{text}"
        );
        // A shell that is there runs, in `/` whatever lh's own directory.
        let there = run(&shell_call("/bin/sh"));
        assert_eq!(there.error, None);
        let mut sink = Vec::new();
        let pwd = ShellCall {
            command: Some("pwd".into()),
            ..shell_call("/bin/sh")
        };
        let ran = execute(
            (&pwd, None),
            &[],
            &mut sink,
            &mut Vec::new(),
            (1024, 1024),
            &flag,
            &clock,
        );
        assert_eq!((ran.unwrap().error, sink), (None, b"/\n".to_vec()));
    }

    #[test]
    fn reports_cut_near_line_ends_never_inside_a_character_and_count_the_gap() {
        let call = shell_call("/bin/sh");
        fuzz!(1000, |rng| {
            let damaged = rng.chance(30);
            let bytes = output(rng, damaged);
            let keep = keep(rng);
            let mut output = Output::new(usize::MAX, keep);
            for piece in rng.split(&bytes, 8192) {
                output.add(piece);
            }
            let first = output.head.clone();
            let run = Run {
                status: Status::Exited,
                error: None,
                exit: None,
                total: output.total,
                lines: output.lines,
                elapsed_ms: 0,
                head: output.head,
                tail: output.tail.into(),
                spawn_error: None,
                escaped: false,
            };
            let (result, text) = run.report((call.store.as_deref(), call.timeout), 0, None);
            assert_eq!(result.output_bytes, bytes.len());
            let valid = std::str::from_utf8(&bytes).is_ok();
            assert!(!valid || !text.contains("\nnot UTF-8"));
            let Some((_, shown)) = text.split_once("\n\n") else {
                return assert!(bytes.is_empty());
            };
            if bytes.len() <= keep {
                return assert_eq!(shown, String::from_utf8_lossy(&bytes));
            }
            let gap = " omitted; load \"0\" for the whole output]\n";

            let (before, tail) = shown.split_once(gap).unwrap();
            let (head, omitted) = before.split_at(before.rfind('[').unwrap());
            if !valid {
                return;
            }
            // The gap starts its own line; the head may end in a cut line.
            assert!(head.is_empty() || head.ends_with('\n'));
            let near = first.len().saturating_sub(CUT_SEARCH);
            let at_line = first[near..].contains(&b'\n');
            let fits = |head: &str| {
                if !bytes.starts_with(head.as_bytes()) {
                    return false;
                }
                let rest = bytes.len() - head.len() - tail.len();
                let lines =
                    newlines(&bytes) - newlines(head.as_bytes()) - newlines(tail.as_bytes());
                let named = match lines {
                    0 => format!("[{rest} bytes"),
                    1 => "[1 line".into(),
                    _ => format!("[{lines} lines"),
                };
                omitted == named
                    && head.ends_with('\n') == at_line
                    && head.len() <= keep / 4
                    && head.len() + CUT_SEARCH >= keep / 4
            };
            let cut = head.strip_suffix('\n').filter(|_| !at_line);
            assert!(fits(head) || cut.is_some_and(fits), "{head:?} {omitted:?}");
            assert!(bytes.ends_with(tail.as_bytes()));
            let most = keep - keep / 4;
            assert!(tail.len() <= most && tail.len() + CUT_SEARCH >= most);
        });
    }
}

#[cfg(test)]
mod cleanup_budget_tests {
    use super::*;
    #[test]
    fn frozen_clock_has_a_literal_cleanup_poll_bound() {
        let dir = lh_testkit::tempdir();
        let clock = Clock::test(Some(dir.path().join("clock")));
        // Independent literal oracles, not the implementation's constants.
        for (duration, productive, quiet) in [
            (Duration::from_secs(1), 1280, 20),
            (Duration::from_millis(200), 256, 4),
        ] {
            for mode in 0..3 {
                let mut budget = CleanupBudget::new(&clock, duration);
                let mut calls = 0;
                while let Some(result) = budget.poll(&clock, || {
                    calls += 1;
                    match mode {
                        0 => Ok(true),
                        1 => Ok(false),
                        _ => Err(Error::new("PollFixture")),
                    }
                }) {
                    assert_eq!(result.is_err(), mode == 2);
                }
                assert_eq!(calls, if mode == 1 { quiet } else { productive });
            }
        }
    }
}

/// One owned leader that joins our group, then blocks until killed or released.
/// Shared with MCP so both production cleanup paths have the same escape case.
#[cfg(test)]
pub(crate) mod escaped_leader {
    use super::*;
    use lh_testkit::{TempDir, joined, mcp_command, tempdir, until};
    use std::{fs, os::unix::net::UnixListener};

    pub(crate) struct Fixture {
        dir: TempDir,
        pub(crate) clock: Clock,
    }
    impl Fixture {
        pub(crate) fn new() -> Self {
            Self {
                dir: tempdir(),
                clock: Clock::test(None),
            }
        }
        pub(crate) fn command(&self) -> Command {
            let root = self.dir.path();
            // Reuse the shipped self-test wrapper: libtest's own stdout is
            // discarded, while fd 3 keeps MCP's protocol pipe open.
            let words = mcp_command(
                "executor::escaped_leader::leader",
                &root.join("leader"),
                &root.join("clock"),
                "",
            );
            let mut command = Command::new(&words[0]);
            command.args(&words[1..]).env_clear().current_dir(root);
            for name in [
                "HOME",
                "XDG_CONFIG_HOME",
                "XDG_STATE_HOME",
                "XDG_CACHE_HOME",
            ] {
                command.env(name, root);
            }
            command
        }
        fn release(&self) {
            // Only this fixture's child listens here. Never signal a PID
            // read from a file; release also makes a broken cleanup joinable.
            let _ = UnixStream::connect(self.dir.path().join("leader.sock"));
        }
        pub(crate) fn finish<T>(&self, worker: thread::JoinHandle<T>, stop: impl FnOnce()) -> T {
            let mut pid = None;
            let _ = until(|| {
                pid = fs::read_to_string(self.dir.path().join("leader"))
                    .ok()
                    .and_then(|text| text.trim().parse::<libc::pid_t>().ok());
                pid.is_some() || worker.is_finished()
            });
            stop();
            let stopped = until(|| worker.is_finished());
            self.release();
            let result = joined(worker);
            let pid = pid.expect("the owned leader never escaped into the parent group");
            assert!(stopped, "cleanup waited on an escaped live leader");
            let mut status = 0;
            // SAFETY: nonblocking reap query for this fixture's owned child,
            // already cleaned by the production worker; no signal is sent.
            let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            let error = std::io::Error::last_os_error();
            assert_eq!(waited, -1, "the leader was not reaped");
            assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
            result
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            self.release();
        }
    }

    #[test]
    fn leader() {
        let Some(ready) = std::env::var_os("LH_TEST_MCP") else {
            return;
        };
        let ready = std::path::PathBuf::from(ready);
        // SAFETY: this process is the synthetic owned child. It changes only
        // its own group, within the session inherited from its direct parent.
        unsafe {
            let group = libc::getpgid(libc::getppid());
            assert!(group > 0);
            assert_eq!(libc::setpgid(0, group), 0);
            assert_eq!(libc::getpgrp(), group);
        }
        let release = UnixListener::bind(ready.with_extension("sock")).unwrap();
        let next = ready.with_extension("next");
        fs::write(&next, std::process::id().to_string()).unwrap();
        fs::rename(next, ready).unwrap();
        let _ = release.accept().unwrap();
    }

    #[test]
    fn timeout_and_cancellation_kill_the_escaped_leader_not_its_new_group() {
        for cancelled in [false, true] {
            let fixture = Fixture::new();
            let command = fixture.command();
            let clock = fixture.clock.clone();
            let flag = Arc::new(Flag::new(false));
            let worker_flag = flag.clone();
            // SAFETY: getpgrp reads this test process's unchanged group ID.
            let group = unsafe { libc::getpgrp() };
            let worker = thread::spawn(move || {
                supervise(
                    (command, None),
                    Streams::Merged,
                    &mut std::io::sink(),
                    (1024, 1024),
                    Duration::from_secs(60),
                    &worker_flag,
                    &clock,
                )
            });
            let run = fixture.finish(worker, || match cancelled {
                true => flag.store(true, std::sync::atomic::Ordering::Release),
                false => fixture.clock.advance(Duration::from_secs(60)),
            });
            let run = run.unwrap();
            let status = if cancelled {
                Status::Cancelled
            } else {
                Status::Timeout
            };
            assert_eq!(run.status, status);
            assert_eq!(run.error, None);
            assert_eq!(run.exit.unwrap().signal(), Some(libc::SIGKILL));
            assert!(!run.escaped, "the owned leader's output must close");
            // SAFETY: read-only query; cleanup must not signal the joined group.
            assert_eq!(unsafe { libc::getpgrp() }, group);
        }
    }
}
