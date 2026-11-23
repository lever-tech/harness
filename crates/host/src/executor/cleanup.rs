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
        let until = grace.until;
        let clock = capture.clock;
        loop {
            let leader_exited = exited(self.pid()).unwrap_or(false);
            if leader_exited {
                capture.exit = ExitWatch::Disarmed;
            }
            if capture.eof() && leader_exited {
                break;
            }
            let Some(polled) = grace.poll(clock, || capture.poll(until, None)) else {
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
        capture.exit = ExitWatch::Disarmed;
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
/// Poll slice used for synthetic test clocks, frozen-clock cleanup budgets,
/// and when an OS exit descriptor cannot be created.
const TICK: Duration = Duration::from_millis(50);

/// Pollable notification that an owned child exited, without reaping it.
enum ExitWatch {
    /// OS-native (or fallback) descriptor that becomes readable (`POLLIN`) on exit.
    Fd(OwnedFd),
    /// The child had already exited (`ESRCH`) before registration attached;
    /// report exit immediately without sleeping in `poll`.
    Exited,
    /// No active exit watch (already observed, or not watching a live child).
    Disarmed,
    /// Could not create an exit watch; fall back to `TICK`-bounded polls.
    Unavailable,
}

impl ExitWatch {
    fn new(pid: libc::pid_t) -> Self {
        #[cfg(target_os = "macos")]
        {
            exit_watch_kqueue(pid)
        }
        #[cfg(target_os = "linux")]
        {
            exit_watch_pidfd(pid)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            exit_watch_thread(pid)
        }
    }
}

#[cfg(target_os = "macos")]
fn exit_watch_kqueue(pid: libc::pid_t) -> ExitWatch {
    // SAFETY: `kqueue` takes no pointers and returns a new, solely owned
    // descriptor on success. Kqueues are not inherited across `fork`.
    let fd = unsafe { libc::kqueue() };
    if fd < 0 {
        return ExitWatch::Unavailable;
    }
    // SAFETY: `kqueue` just returned this live descriptor; `OwnedFd` takes sole ownership.
    let kq = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: `kq` is live and solely owned here; `F_SETFD` only sets close-on-exec.
    if unsafe { libc::fcntl(kq.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return ExitWatch::Unavailable;
    }
    let change = libc::kevent {
        ident: pid as libc::uintptr_t,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    loop {
        // SAFETY: `kq` is a live kqueue descriptor, `change` is one initialized
        // registration, and no output buffer or timeout is passed.
        let rc = unsafe {
            libc::kevent(
                kq.as_raw_fd(),
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if rc == 0 {
            return ExitWatch::Fd(kq);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if error.raw_os_error() == Some(libc::ESRCH) {
            // `pid` is our owned, unreaped child: `ESRCH` means it already
            // exited into a zombie before `kevent` attached.
            return ExitWatch::Exited;
        }
        return ExitWatch::Unavailable;
    }
}

#[cfg(target_os = "linux")]
fn exit_watch_pidfd(pid: libc::pid_t) -> ExitWatch {
    // Pass flags = 0 (Linux 5.3+) rather than `PIDFD_NONBLOCK` (Linux 5.10+):
    // we only `poll()` and `close()` the descriptor, never `waitid(P_PIDFD)`.
    // SAFETY: `SYS_pidfd_open` accepts `(pid_t, unsigned int)` and returns a
    // new close-on-exec descriptor on success or -1 with errno set.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0 as libc::c_uint) };
    if fd >= 0 {
        // SAFETY: `pidfd_open` just returned this live descriptor; `OwnedFd` takes sole ownership.
        return ExitWatch::Fd(unsafe { OwnedFd::from_raw_fd(fd as RawFd) });
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => ExitWatch::Exited,
        Some(libc::ENOSYS | libc::EPERM) => exit_watch_thread(pid),
        _ => ExitWatch::Unavailable,
    }
}

/// Fallback for kernels or seccomp policies without `pidfd_open`: a thread
/// waits for `pid` without reaping and closes its end of a socket pair.
#[cfg(not(target_os = "macos"))]
fn exit_watch_thread(pid: libc::pid_t) -> ExitWatch {
    let Ok((exit, signal)) = pair() else {
        return ExitWatch::Unavailable;
    };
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
    if std::thread::Builder::new()
        .name("exit".into())
        .spawn(waiter)
        .is_err()
    {
        return ExitWatch::Unavailable;
    }
    ExitWatch::Fd(OwnedFd::from(exit))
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
