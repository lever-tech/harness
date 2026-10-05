//! Supervised children: an own process group, bounded capture, and group
//! cleanup. The leader is not reaped until group cleanup.
use crate::{
    cancel::{self, Flag},
    conversation::{self, Status, ToolResult},
    error::{Error, Result},
};
use std::{
    borrow::Cow,
    collections::VecDeque,
    ffi::OsString,
    io::{Read, Write},
    os::{
        fd::OwnedFd,
        unix::{
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::PathBuf,
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

/// One shell call, decoded before policy runs. It and the turn's environment
/// stay fixed while awaiting approval.
#[derive(Clone)]
pub struct ShellCall {
    pub tool_call_id: String,
    pub command: String,
    /// Shown to the user instead of the command.
    pub description: String,
    pub cwd: PathBuf,
    pub shell: PathBuf,
    pub timeout_s: u32,
}
/// Runs `call` with only `environment`; stdout and stderr go to `sink`, and
/// about `keep` bytes from their start and end stay in memory.
pub fn execute(
    call: &ShellCall,
    environment: &[(OsString, OsString)],
    sink: &mut dyn Write,
    (limit, keep): (usize, usize),
    flag: &Flag,
) -> Result<Run> {
    let mut command = Command::new(&call.shell);
    command
        .arg("-c")
        .arg(&call.command)
        .current_dir(&call.cwd)
        .env_clear()
        .envs(environment.iter().cloned());
    let deadline = Instant::now() + Duration::from_secs(call.timeout_s.into());
    supervise(command, true, sink, (limit, keep), deadline, flag)
}

/// Runs `command` in its own process group with empty stdin, and copies at
/// most `limit` bytes of its stdout (and stderr with `merge`) to `sink`,
/// keeping the first quarter of `keep` and the last of the rest. The group is
/// stopped when the leader exits, at `deadline`, or when `flag` is set.
pub fn supervise(
    mut command: Command,
    merge: bool,
    sink: &mut dyn Write,
    (limit, keep): (usize, usize),
    deadline: Instant,
    flag: &Flag,
) -> Result<Run> {
    cancel::check(flag)?;
    let (input, output) = UnixStream::pair()?;
    input.set_nonblocking(true)?;
    if merge {
        command.stderr(Stdio::from(OwnedFd::from(output.try_clone()?)));
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(OwnedFd::from(output)))
        .process_group(0);
    let child = command.spawn();
    // The command keeps its copy of the pipe; EOF needs it closed.
    drop(command);
    let mut capture = Capture {
        input,
        sink,
        head: Vec::with_capacity(keep / 4),
        tail: VecDeque::with_capacity(keep - keep / 4),
        keep: (keep / 4, keep - keep / 4),
        total: 0,
        lines: 0,
        limit,
        eof: false,
    };
    let Ok(child) = child else {
        return Ok(capture.end(Status::SpawnFailed, None));
    };
    let mut child = OwnedChild(Some(child));
    let started = Instant::now();
    let mut status = capture.watch(child.pid(), deadline, flag);
    let exit = child.stop(&mut capture, &mut status)?;
    capture.drain(&mut status);
    let mut run = capture.end(status, Some(exit));
    run.elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    Ok(run)
}

/// What a supervised child did, and the start and end of its output.
pub struct Run {
    pub status: Status,
    pub exit: Option<ExitStatus>,
    pub total: usize,
    /// Newlines in all the output.
    pub lines: usize,
    /// How long the call took, set once it ends.
    pub elapsed_ms: u64,
    pub head: Vec<u8>,
    pub tail: Vec<u8>,
}
impl Run {
    /// The output as kept, when none was left out.
    pub fn whole(self) -> Option<Vec<u8>> {
        let whole = self.head.len() + self.tail.len() == self.total;
        whole.then(|| [self.head, self.tail].concat())
    }
    /// The result and the text the model reads: what happened, notes, a
    /// blank line, then the output, cut in the middle if it is long.
    pub fn report(mut self, call: &ShellCall, artifact: &str) -> (ToolResult, String) {
        let full = format!("$HARNESS_SESSION_DIR/{artifact}");
        let mut gap = String::new();
        if self.head.len() + self.tail.len() < self.total {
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
            gap = format!("{newline}[{omitted} omitted; full output in {full}]\n");
        }
        let (head, tail) = (
            String::from_utf8_lossy(&self.head),
            String::from_utf8_lossy(&self.tail),
        );
        let lossy = matches!(head, Cow::Owned(_)) || matches!(tail, Cow::Owned(_));
        let result = ToolResult {
            exit_code: self.exit.and_then(|e| e.code()),
            signal: self.exit.and_then(|e| e.signal()),
            output_bytes: self.total,
            elapsed_ms: Some(self.elapsed_ms),
            artifact: Some(artifact.into()),
            ..ToolResult::new(self.status)
        };
        let mut text = result.headline();
        match self.status {
            Status::Timeout => {
                let most = conversation::TIMEOUT_LIMIT;
                text += &format!(
                    "\ntime limit {}s; timeout_s can be up to {most}",
                    call.timeout_s
                );
            }
            Status::SpawnFailed if !call.cwd.is_dir() => {
                text += &format!("\ncwd {} is not a directory", call.cwd.display());
            }
            _ => {}
        }
        if lossy {
            text += &format!("\nnot UTF-8: shown with U+FFFD; exact bytes in {full}");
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

struct Capture<'a> {
    input: UnixStream,
    sink: &'a mut dyn Write,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    /// The most bytes `head` and `tail` hold.
    keep: (usize, usize),
    total: usize,
    lines: usize,
    limit: usize,
    eof: bool,
}
impl Capture<'_> {
    fn tick(&mut self) -> Result<()> {
        if self.eof {
            return Ok(());
        }
        let mut bytes = [0u8; 8192];
        // One read per tick: an output flood cannot starve cancellation or deadlines.
        match self.input.read(&mut bytes) {
            Ok(0) => self.eof = true,
            Ok(count) => {
                let keep = count.min(self.limit - self.total);
                let bytes = &bytes[..keep];
                self.sink.write_all(bytes)?;
                self.total += keep;
                self.lines += bytes.iter().filter(|&&b| b == b'\n').count();
                let room = self.keep.0 - self.head.len();
                let (head, rest) = bytes.split_at(room.min(keep));
                self.head.extend_from_slice(head);
                let tail = self.keep.1;
                let discard = (self.tail.len() + rest.len()).saturating_sub(tail);
                self.tail.drain(..discard.min(self.tail.len()));
                self.tail.extend(&rest[rest.len().saturating_sub(tail)..]);
                if keep != count {
                    return Err(Error::new("OutputLimit"));
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }
    /// One tick, then a short sleep if nothing happened.
    fn poll(&mut self) -> Result<()> {
        let before = (self.total, self.eof);
        let result = self.tick();
        if (self.total, self.eof) == before {
            std::thread::sleep(Duration::from_millis(5));
        }
        result
    }
    /// Reads output until the leader exits, the capture fails, the flag is
    /// set, or the deadline passes. Returns the status that says which.
    fn watch(&mut self, pid: libc::pid_t, deadline: Instant, flag: &Flag) -> Status {
        loop {
            if let Err(error) = self.poll() {
                return failed(&error);
            }
            if cancel::check(flag).is_err() {
                return Status::Cancelled;
            }
            match exited(pid) {
                Ok(true) => return Status::Exited,
                Ok(false) => {}
                Err(_) => return Status::CleanupFailed,
            }
            if Instant::now() >= deadline {
                return Status::Timeout;
            }
        }
    }
    /// Reads what the group left in the pipe, for at most a second.
    fn drain(&mut self, status: &mut Status) {
        let deadline = Instant::now() + Duration::from_secs(1);
        while !self.eof && Instant::now() < deadline {
            if let Err(error) = self.poll() {
                if *status == Status::Exited {
                    *status = failed(&error);
                }
                return;
            }
        }
        if !self.eof && *status == Status::Exited {
            *status = Status::CleanupFailed;
        }
    }
    fn end(self, mut status: Status, exit: Option<ExitStatus>) -> Run {
        if self.sink.flush().is_err() {
            status = Status::CaptureFailed;
        }
        if status == Status::Exited && exit.and_then(|e| e.signal()).is_some() {
            status = Status::Signaled;
        }
        Run {
            status,
            exit,
            total: self.total,
            lines: self.lines,
            elapsed_ms: 0,
            head: self.head,
            tail: self.tail.into(),
        }
    }
}
struct OwnedChild(Option<Child>);
impl OwnedChild {
    fn pid(&self) -> libc::pid_t {
        self.0.as_ref().unwrap().id() as libc::pid_t
    }
    /// TERM the group, keep reading during a grace period that ends early
    /// once the leader exited and the output closed, KILL the group, then
    /// reap the leader.
    fn stop(&mut self, capture: &mut Capture<'_>, status: &mut Status) -> Result<ExitStatus> {
        if signal_group(self.pid(), libc::SIGTERM).is_err() {
            *status = Status::CleanupFailed;
        }
        // Drain during grace so a full output pipe does not prevent graceful exit.
        let grace = Instant::now() + Duration::from_millis(200);
        while Instant::now() < grace && !(capture.eof && exited(self.pid()).unwrap_or(false)) {
            if let Err(error) = capture.poll()
                && *status == Status::Exited
            {
                *status = failed(&error);
            }
        }
        if signal_group(self.pid(), libc::SIGKILL).is_err() {
            *status = Status::CleanupFailed;
            // SAFETY: the exact child has not been reaped, so this PID is still ours.
            unsafe {
                libc::kill(self.pid(), libc::SIGKILL);
            }
        }
        let exit = self.0.as_mut().unwrap().wait()?;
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
fn exited(pid: libc::pid_t) -> Result<bool> {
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
                return Ok(info.si_pid() == pid);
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
    if error.raw_os_error() == Some(libc::EPERM) && only_zombie_leader(pid) {
        return Ok(());
    }
    Err(error.into())
}
#[cfg(target_os = "macos")]
fn only_zombie_leader(pid: libc::pid_t) -> bool {
    let mut pids = [0i32; 1024];
    // SAFETY: libproc PROC_PGRP_ONLY is 2; buffer is writable and length is in bytes.
    // Darwin returns EPERM for zombie-only groups; never suppress a live-member error.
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
            .all(|&p| p == 0 || p == pid)
        && exited(pid).unwrap_or(false)
}

/// The status for a capture that stopped with `error`.
fn failed(error: &Error) -> Status {
    match error.name() {
        "OutputLimit" => Status::OutputLimit,
        _ => Status::CaptureFailed,
    }
}
