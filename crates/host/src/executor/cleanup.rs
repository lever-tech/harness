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
