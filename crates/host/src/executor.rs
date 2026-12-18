//! Supervised children: an own process group, bounded capture, and group
//! cleanup. The leader is not reaped until group cleanup. Startup protection
//! keeps inherited descriptors out of these children.
pub mod inherited;
pub mod separate;

use crate::{
    cancel::{self, Flag},
    clock::Clock,
    error::PathLabel,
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
    io::{Read, Seek, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{
            fs::OpenOptionsExt,
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex, PoisonError},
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
pub(crate) fn volatile(name: &OsStr) -> bool {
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
use lh_core::argv::{INPUT, InputMode};
#[cfg(test)]
use std::thread;

use lh_core::tool::ShellCall;

/// What `load` names, opened for a call to read.
#[derive(Clone)]
pub struct Input {
    /// As the call gave it: a name, a number, or `MOUNT/PATH`.
    pub name: String,
    pub bytes: u64,
    pub file: Arc<File>,
}
/// Runs `call` through its shell, in the directory the call names, with
/// `variables` and then the shell's own. Stdout and stderr go to `sink`, and
/// about `keep` bytes from their start and end stay in memory. With
/// `call.view`, stdout goes to `file` instead, up to `FILE_LIMIT`. Stdin is
/// `stdin`, the input's own file, or the command itself when the shell reads
/// it there, so a command that reads none of it, or stops early, is never
/// waited on.
pub fn execute(
    (call, stdin): (&ShellCall, Option<&File>),
    variables: &[(OsString, OsString)],
    sink: &mut dyn Write,
    file: &mut Vec<u8>,
    (limit, keep): (usize, usize),
    flag: &Flag,
    clock: &Clock,
) -> Result<Run> {
    let streams = match call.view {
        true => Streams::Apart(file, lh_core::media::FILE_LIMIT),
        false => Streams::Merged,
    };
    shell_execute(
        (call, stdin),
        variables,
        streams,
        sink,
        (limit, keep),
        flag,
        clock,
    )
}

fn shell_execute(
    (call, stdin): (&ShellCall, Option<&File>),
    variables: &[(OsString, OsString)],
    streams: Streams<'_>,
    sink: &mut dyn Write,
    (limit, keep): (usize, usize),
    flag: &Flag,
    clock: &Clock,
) -> Result<Run> {
    let cmd = call.command.as_deref().expect("process command");
    let mut command = Command::new(&call.shell.program);
    let input = match call.input {
        InputMode::Arg => {
            with_command(&mut command, &call.shell.args, cmd);
            stdin.map(File::try_clone).transpose()?
        }
        InputMode::Stdin => {
            command.args(&call.shell.args);
            Some(command_file(cmd)?)
        }
    };
    command
        .current_dir(call.cwd.as_deref().unwrap_or(Path::new("/")))
        .env_clear()
        .envs(variables.iter().cloned())
        .envs(call.env.iter());
    let command = (command, input);
    let timeout = (call.timeout > 0).then(|| Duration::from_secs(call.timeout.into()));
    let mut run = supervise(command, streams, sink, (limit, keep), timeout, flag, clock)?;
    run.max_timeout = call.max_timeout;
    // The system's reason names no program, so a shell it could not start is
    // named here as what runs the tool's commands. A directory that is gone
    // fails the start with the same reason as a missing program: it is named
    // instead, or the model retries a shell that is there.
    if run.error == Some(SPAWN_FAILED) {
        let program = &call.shell.program;
        let gone = (call.cwd.as_deref()).filter(|cwd| !cwd.is_dir());
        let shell = |reason: String| match gone {
            Some(cwd) => format!(
                "{}: no such directory (the directory this tool's commands run in)",
                cwd.display()
            ),
            None => format!(
                "{}: {reason} (the program that runs this tool's commands)",
                program.display()
            ),
        };
        run.spawn_error = run.spawn_error.map(shell);
    }
    Ok(run)
}

/// The launcher's words, with `cmd` where a word is `{input}`, else as its
/// last argument: a shell reads it either way.
fn with_command(command: &mut Command, args: &[String], cmd: &str) {
    if !args.iter().any(|arg| arg == INPUT) {
        command.args(args).arg(cmd);

        return;
    }
    let words = (args.iter()).map(|arg| match arg == INPUT {
        true => cmd,
        false => arg.as_str(),
    });
    command.args(words);
}

/// A file holding `cmd`, with no name left on disk and read from its start:
/// a shell that reads its command on stdin, and one that ignores it or stops
/// early, never waits on a pipe, however long the command is.
fn command_file(cmd: &str) -> Result<File> {
    let dir = std::env::temp_dir();
    let name = format!("lh-stdin-{}", crate::file::random()?);
    let path = dir.join(name);
    let mut options = std::fs::OpenOptions::new();
    let mut file = options
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|error| Error::from(error).path(&path))?;
    // The name goes before a byte is written: nothing is left behind.
    std::fs::remove_file(&path).map_err(|error| Error::from(error).path(&path))?;
    file.write_all(cmd.as_bytes())?;
    file.seek(std::io::SeekFrom::Start(0))?;

    Ok(file)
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
    /// Stdout as text; stderr bounded separately, draining excess without stopping.
    Separate(&'a mut dyn Write, usize, &'a mut bool),
}

// One start at a time, and no pair made beside it.
//
// Where a descriptor cannot be made close-on-exec as it is made (macOS: a
// pipe, a pair), a start between the two steps hands the child a copy for
// its whole life: the other end does not end while that child lives. A
// start makes such pipes itself, for the child's own streams, so two
// starts are kept apart too. The final output check takes it as well:
// every copy a start holds until exec is gone then.
static SPAWNING: Mutex<()> = Mutex::new(());

/// Starts a child, with no other start and no pair beside it.
pub fn spawn(command: &mut Command) -> std::io::Result<Child> {
    #[cfg(target_os = "macos")]
    // SAFETY: the hook makes two kinds of system call on memory of its own
    // stack, which is what may run between a fork and an exec.
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(only_its_streams);
    }
    let _alone = SPAWNING.lock().unwrap_or_else(PoisonError::into_inner);

    command.spawn()
}

/// In the child a start has forked: every descriptor but its three streams
/// is closed by its exec.
///
/// macOS cannot make a socket, an accepted connection or a pipe
/// close-on-exec as it is made, and what the standard library makes is not
/// made under [`SPAWNING`]: a start between the two steps would hand the
/// child a listener or a connection for its whole life, and the other side
/// would not see it end.
#[cfg(target_os = "macos")]
fn only_its_streams() -> std::io::Result<()> {
    close_on_exec(&mut [UNLISTED; 1024]);
    Ok(())
}
#[cfg(target_os = "macos")]
const UNLISTED: libc::proc_fdinfo = libc::proc_fdinfo {
    proc_fd: 0,
    proc_fdtype: 0,
};

/// Marks every descriptor of this process above its three streams
/// close-on-exec, with `list` as the room to list them in. It allocates
/// nothing and takes no lock: a forked child may run it.
#[cfg(target_os = "macos")]
fn close_on_exec(list: &mut [libc::proc_fdinfo]) {
    let mark = |fd: libc::c_int| {
        if fd > 2 {
            // SAFETY: sets one flag of a descriptor number; a number that
            // names nothing is an error this passes over.
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
    };
    let size = size_of_val(list);
    // SAFETY: a writable list of `size` bytes, for this process's own table.
    let bytes = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDLISTFDS,
            0,
            list.as_mut_ptr().cast(),
            size as libc::c_int,
        )
    };
    match usize::try_from(bytes) {
        Ok(bytes) if 0 < bytes && bytes < size => list[..bytes / size_of::<libc::proc_fdinfo>()]
            .iter()
            .for_each(|open| mark(open.proc_fd)),
        // No list, or one that came back full and may have left some out:
        // every number the limit lets a descriptor have.
        // SAFETY: getdtablesize takes nothing and reads no memory.
        _ => (3..unsafe { libc::getdtablesize() }).for_each(mark),
    }
}

/// A connected pair no child gets by accident.
pub fn pair() -> std::io::Result<(UnixStream, UnixStream)> {
    let _alone = SPAWNING.lock().unwrap_or_else(PoisonError::into_inner);

    UnixStream::pair()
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
    timeout: impl Into<Option<Duration>>,
    flag: &Flag,
    clock: &Clock,
) -> Result<Run> {
    cancel::check(flag)?;
    let (input, output) = pair()?;
    input.set_nonblocking(true)?;
    let mut capture = Capture {
        text: Stream::new(input, sink, Output::new(limit, keep), "OutputLimit"),
        file: None,
        exit: ExitWatch::Disarmed,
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
        Streams::Separate(sink, most, dropped) => {
            let (input, stderr) = pair()?;
            input.set_nonblocking(true)?;
            command.stdout(Stdio::from(OwnedFd::from(output)));
            command.stderr(Stdio::from(OwnedFd::from(stderr)));
            let mut stream = Stream::new(input, sink, Output::new(most, 0), "");
            stream.dropped = Some(dropped);
            capture.file = Some(stream);
        }
        Streams::Apart(file, most) => {
            let (input, stdout) = pair()?;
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
    let child = spawn(&mut command);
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
    capture.exit = ExitWatch::new(child.pid());
    let deadline = timeout.into().map(|limit| started + limit);
    let mut end = capture.watch(child.pid(), deadline, flag);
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
/// The whole stdout of `command`: at most `limit` bytes, and exit 0 within
/// `timeout`; else `failed`, with the exit code. Its stderr is discarded: a
/// command it reads for may hold a secret, and a shell quotes the words it
/// could not run.
pub fn output(
    mut command: Command,
    (limit, timeout): (usize, Duration),
    failed: &'static str,
    flag: &Flag,
    clock: &Clock,
) -> Result<Vec<u8>> {
    command.stderr(Stdio::null());

    let sink = &mut std::io::sink();
    let bounds = (limit, limit);
    let run = supervise(
        (command, None),
        Streams::Stdout,
        sink,
        bounds,
        timeout,
        flag,
        clock,
    )?;
    cancel::check(flag)?;

    let done = run.status == Status::Exited && run.exit.is_some_and(|exit| exit.success());
    match run.exit {
        _ if done => run.whole().ok_or(Error::new(failed)),
        exit => Err(exit_error(failed, exit)),
    }
}
/// `failed`, with the exit code when there is one.
pub(crate) fn exit_error(failed: &'static str, exit: Option<ExitStatus>) -> Error {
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
        max_timeout: conversation::TIMEOUT_LIMIT,
    })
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
    /// Configured maximum timeout for this shell; `0` means no limit.
    pub max_timeout: u32,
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
            max_timeout: conversation::TIMEOUT_LIMIT,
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
        let (saved, lossy, output) = self.display(store, &number.to_string());
        let result = ToolResult {
            exit_code: self.exit.and_then(|e| e.code()),
            signal: self.exit.and_then(|e| e.signal()),
            output_bytes: self.total,
            elapsed_ms: Some(self.elapsed_ms),
            error: self.error.map(Into::into),
            ..ToolResult::new(self.status)
        };
        let mut text = result.headline();
        match (self.status, self.error) {
            (Status::Timeout, _) => {
                if self.max_timeout == 0 {
                    text += &format!("\ntime limit {timeout}s; pass timeout 0 for no limit");
                } else {
                    let most = self.max_timeout;
                    text += &format!("\ntime limit {timeout}s; timeout can be up to {most}");
                }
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
    dropped: Option<&'a mut bool>,
}
impl<'a> Stream<'a> {
    fn new(input: UnixStream, sink: &'a mut dyn Write, output: Output, full: &'static str) -> Self {
        Self {
            input,
            sink,
            output,
            eof: false,
            full,
            dropped: None,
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
                        match self.dropped.as_mut() {
                            Some(dropped) => **dropped = true,
                            None => return Err(Error::new(self.full)),
                        }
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
    /// Notification that the leader exited; disarmed once observed.
    exit: ExitWatch,
    clock: &'a Clock,
}
impl<'a> Capture<'a> {
    fn streams(&mut self) -> impl Iterator<Item = &mut Stream<'a>> {
        std::iter::once(&mut self.text).chain(&mut self.file)
    }
    fn eof(&self) -> bool {
        self.text.eof && self.file.as_ref().is_none_or(|s| s.eof)
    }
    /// Remaining wait in milliseconds for `libc::poll`, or `None` once
    /// `deadline` has passed. Under a real clock with an exit fd (or post-exit
    /// drain), waits until `deadline` without periodic wakeups; under a
    /// synthetic test clock or an unavailable exit watch, caps the slice at
    /// `TICK` so manual clock advances and fallback exit checks never hang.
    fn poll_timeout_ms(&self, deadline: Option<Instant>) -> Option<libc::c_int> {
        let Some(deadline) = deadline else {
            return if !self.clock.runs() || matches!(self.exit, ExitWatch::Unavailable) {
                Some(TICK.as_millis().clamp(1, libc::c_int::MAX as u128) as libc::c_int)
            } else {
                Some(-1)
            };
        };
        let remaining = deadline.saturating_duration_since(self.clock.now());
        if remaining.is_zero() {
            return None;
        }
        let wait = if !self.clock.runs() || matches!(self.exit, ExitWatch::Unavailable) {
            remaining.min(TICK)
        } else {
            remaining
        };
        let millis = wait.as_millis() + u128::from(wait.subsec_nanos() % 1_000_000 != 0);
        Some(millis.clamp(1, libc::c_int::MAX as u128) as libc::c_int)
    }
    /// One tick; if nothing happened, waits for a pipe, cancellation wake fd,
    /// the leader's exit fd, or `deadline`.
    fn poll(&mut self, deadline: Option<Instant>, wake: Option<RawFd>) -> Result<bool> {
        let mut moved = false;
        for stream in self.streams() {
            moved |= stream.tick()?;
        }
        if moved {
            return Ok(true);
        }
        if matches!(self.exit, ExitWatch::Exited) {
            // The leader entered exit before the watch attached: return at once
            // so `watch` can check `exited(pid)`, and keep `TICK`-bounded polls
            // until `exited(pid)` confirms zombie state.
            self.exit = ExitWatch::Unavailable;
            return Ok(false);
        }
        let Some(timeout_ms) = self.poll_timeout_ms(deadline) else {
            return Ok(false);
        };
        let mut fds = self.waiting();
        if let Some(fd) = wake {
            fds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let exit_index = match &self.exit {
            ExitWatch::Fd(fd) => {
                let index = fds.len();
                fds.push(libc::pollfd {
                    fd: fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                Some(index)
            }
            ExitWatch::Exited | ExitWatch::Disarmed | ExitWatch::Unavailable => None,
        };
        let ptr = if fds.is_empty() {
            std::ptr::null_mut()
        } else {
            fds.as_mut_ptr()
        };
        // SAFETY: `ptr` is either null with count 0 or points to `fds.len()`
        // initialized, live `pollfd` entries for the duration of the call.
        let ready = unsafe { libc::poll(ptr, fds.len() as libc::nfds_t, timeout_ms) };
        // An exit fd stays readable once triggered; stop polling it, but keep
        // `TICK`-bounded waits until `exited(pid)` confirms zombie state (on
        // macOS `NOTE_EXIT` can fire in `exit1()` before `waitid` sees `SZOMB`).
        if ready > 0
            && let Some(index) = exit_index
            && fds[index].revents != 0
        {
            self.exit = ExitWatch::Unavailable;
        }
        Ok(false)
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
    fn watch(&mut self, pid: libc::pid_t, deadline: Option<Instant>, flag: &Flag) -> End {
        if cancel::check(flag).is_err() {
            return (Status::Cancelled, None);
        }
        let wake = match flag.wake_fd() {
            Ok(fd) => fd,
            Err(error) => return failed(&error),
        };
        loop {
            if let Err(error) = self.poll(deadline, Some(wake)) {
                return failed(&error);
            }
            if cancel::check(flag).is_err() {
                return (Status::Cancelled, None);
            }
            match exited(pid) {
                Ok(true) => {
                    self.exit = ExitWatch::Disarmed;
                    return EXITED;
                }
                Ok(false) => {}
                Err(_) => return CLEANUP,
            }
            if deadline.is_some_and(|deadline| self.clock.now() >= deadline) {
                return (Status::Timeout, None);
            }
        }
    }
    /// Reads what the group left for at most a second, then checks once more
    /// with no sibling spawn in flight. Until exec finishes, a sibling's copy
    /// can keep the pipe open without any process having left this group.
    fn drain(&mut self, end: &mut End) -> bool {
        self.drain_after(end, || {})
    }
    fn drain_after(&mut self, end: &mut End, before_idle: impl FnOnce()) -> bool {
        let clock = self.clock;
        let mut budget = CleanupBudget::new(clock, Duration::from_secs(1));
        let until = budget.until;
        while !self.eof() {
            let Some(polled) = budget.poll(clock, || self.poll(Some(until), None)) else {
                break;
            };
            if let Err(error) = polled {
                if *end == EXITED {
                    *end = failed(&error);
                }
                return false;
            }
        }
        if self.eof() {
            return false;
        }

        before_idle();
        let _idle = SPAWNING.lock().unwrap_or_else(PoisonError::into_inner);
        for stream in self.streams() {
            if let Err(error) = stream.tick() {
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
            max_timeout: conversation::TIMEOUT_LIMIT,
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
include!("executor/cleanup.rs");

#[cfg(test)]
mod tests {
    include!("executor/tests_0.rs");
}

#[cfg(test)]
mod cleanup_budget_tests {
    include!("executor/cleanup_budget_tests_0.rs");
}

/// One owned leader that joins our group, then blocks until killed or released.
/// Shared with MCP so both production cleanup paths have the same escape case.
#[cfg(test)]
pub(crate) mod escaped_leader {
    include!("executor/escaped_leader_0.rs");
}
