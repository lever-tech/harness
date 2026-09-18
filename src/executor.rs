//! Fresh shells and bounded capture. The leader is not reaped until group cleanup.
use crate::{
    cancel::{self, Flag},
    error::{Error, Result},
    private::Directory,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Serialize;
use std::{
    collections::VecDeque,
    ffi::OsString,
    fs::File,
    io::{Read, Write},
    os::{
        fd::OwnedFd,
        unix::{
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Serialize)]
pub struct Execution {
    pub status: &'static str,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub output: String,
    pub encoding: &'static str,
    pub output_bytes: usize,
    pub omitted_bytes: usize,
    pub artifact: String,
    pub complete: bool,
}
impl Execution {
    pub fn failure(&self) -> Option<Error> {
        match self.status {
            "exited" | "signaled" => None,
            "cancelled" => Some(Error::new("Canceled")),
            "timeout" => Some(Error::new("CommandTimeout")),
            "output_limit" => Some(Error::new("OutputLimit")),
            "spawn_failed" => Some(Error::new("SpawnFailed")),
            "capture_failed" => Some(Error::new("CaptureFailed")),
            _ => Some(Error::new("CleanupFailed")),
        }
    }
}
pub struct Options<'a> {
    pub command: &'a str,
    pub cwd: &'a Path,
    pub shell: &'a Path,
    pub timeout_ms: u32,
    pub output_limit: usize,
}
pub fn execute(
    options: Options<'_>,
    environment: &[(OsString, OsString)],
    directory: &Directory,
    artifact: &str,
    flag: &Flag,
) -> Result<Execution> {
    cancel::check(flag)?;
    if !crate::session::artifact_name(artifact) {
        return Err(Error::new("InvalidArtifact"));
    }
    let mut capture = Capture {
        artifact: directory.file(artifact, true, true)?,
        tail: VecDeque::with_capacity(64 * 1024),
        total: 0,
        limit: options.output_limit,
        eof: false,
    };
    let (mut input, output) = UnixStream::pair()?;
    input.set_nonblocking(true)?;
    let stdout: OwnedFd = output.try_clone()?.into();
    let stderr: OwnedFd = output.into();
    let child = Command::new(options.shell)
        .arg("-c")
        .arg(options.command)
        .current_dir(options.cwd)
        .env_clear()
        .envs(environment.iter().cloned())
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .process_group(0)
        .spawn();
    let mut result = Execution {
        status: "spawn_failed",
        exit_code: None,
        signal: None,
        output: String::new(),
        encoding: "utf8",
        output_bytes: 0,
        omitted_bytes: 0,
        artifact: artifact.into(),
        complete: false,
    };
    let Ok(child) = child else {
        return Ok(result);
    };
    let mut child = OwnedChild(Some(child));
    let deadline = Instant::now() + Duration::from_millis(options.timeout_ms.into());
    result.status = loop {
        let before = capture.total;
        if let Err(error) = capture.tick(&mut input) {
            break if error.name() == "OutputLimit" {
                "output_limit"
            } else {
                "capture_failed"
            };
        }
        if cancel::check(flag).is_err() {
            break "cancelled";
        }
        match exited(child.pid()) {
            Ok(true) => break "exited",
            Ok(false) => {}
            Err(_) => break "cleanup_failed",
        }
        if Instant::now() >= deadline {
            break "timeout";
        }
        if capture.total == before {
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    if signal_group(child.pid(), libc::SIGTERM).is_err() {
        result.status = "cleanup_failed";
    }
    // Drain during grace so a full output pipe does not prevent graceful exit.
    let grace = Instant::now() + Duration::from_millis(200);
    while Instant::now() < grace {
        let before = capture.total;
        if let Err(error) = capture.tick(&mut input)
            && result.status == "exited"
        {
            result.status = if error.name() == "OutputLimit" {
                "output_limit"
            } else {
                "capture_failed"
            };
        }
        if capture.total == before {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    if signal_group(child.pid(), libc::SIGKILL).is_err() {
        result.status = "cleanup_failed";
        // SAFETY: the exact child has not been reaped, so this PID is still ours.
        unsafe {
            libc::kill(child.pid(), libc::SIGKILL);
        }
    }
    let status = child.0.as_mut().unwrap().wait()?;
    child.0.take();
    let drain_deadline = Instant::now() + Duration::from_secs(1);
    while !capture.eof && Instant::now() < drain_deadline {
        let before = capture.total;
        if let Err(error) = capture.tick(&mut input) {
            if matches!(result.status, "exited" | "signaled") {
                result.status = if error.name() == "OutputLimit" {
                    "output_limit"
                } else {
                    "capture_failed"
                };
            }
            break;
        }
        if !capture.eof && capture.total == before {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    if !capture.eof && result.status == "exited" {
        result.status = "cleanup_failed";
    }
    if capture.artifact.flush().is_err() {
        result.status = "capture_failed";
    }
    result.exit_code = status.code();
    result.signal = status.signal();
    if result.status == "exited" && result.signal.is_some() {
        result.status = "signaled";
    }
    let tail: Vec<u8> = capture.tail.into_iter().collect();
    result.output_bytes = capture.total;
    result.omitted_bytes = capture.total - tail.len();
    result.output = match String::from_utf8(tail) {
        Ok(text) => text,
        Err(error) => {
            result.encoding = "base64";
            STANDARD.encode(error.as_bytes())
        }
    };
    result.complete = capture.eof && matches!(result.status, "exited" | "signaled");
    Ok(result)
}
struct Capture {
    artifact: File,
    tail: VecDeque<u8>,
    total: usize,
    limit: usize,
    eof: bool,
}
impl Capture {
    fn tick(&mut self, input: &mut UnixStream) -> Result<()> {
        if self.eof {
            return Ok(());
        }
        let mut bytes = [0u8; 8192];
        // One read per tick: an output flood cannot starve cancellation or deadlines.
        match input.read(&mut bytes) {
            Ok(0) => self.eof = true,
            Ok(count) => {
                let keep = count.min(self.limit - self.total);
                self.artifact.write_all(&bytes[..keep])?;
                self.total += keep;
                let discard = (self.tail.len() + keep).saturating_sub(64 * 1024);
                self.tail.drain(..discard);
                self.tail.extend(&bytes[..keep]);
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
}
struct OwnedChild(Option<Child>);
impl OwnedChild {
    fn pid(&self) -> libc::pid_t {
        self.0.as_ref().unwrap().id() as libc::pid_t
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn output_exit_timeout_and_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Directory::create(&tmp.path().join("session")).unwrap();
        let flag = Flag::new(false);
        for (i, (command, timeout, limit, expected)) in [
            (
                "printf hello; printf error >&2; exit 7",
                1000,
                1024,
                "exited",
            ),
            ("while :; do :; done", 20, 1024, "timeout"),
            (
                "while :; do printf 0123456789; done",
                1000,
                32,
                "output_limit",
            ),
            ("sleep 30 & exit 0", 1000, 1024, "exited"),
        ]
        .into_iter()
        .enumerate()
        {
            let result = execute(
                Options {
                    command,
                    cwd: tmp.path(),
                    shell: Path::new("/bin/sh"),
                    timeout_ms: timeout,
                    output_limit: limit,
                },
                &[],
                &dir,
                &format!("tool-{i}.bin"),
                &flag,
            )
            .unwrap();
            assert_eq!(result.status, expected);
            assert!(result.output_bytes <= limit);
            if i == 0 {
                assert_eq!(result.output, "helloerror");
                assert_eq!(result.exit_code, Some(7));
            }
        }
    }
}
