//! Process signals wake the tty loop; restoration precedes forwarding termination.
use lh_core::error::{Error, Result};
use std::{
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

static ACTIVE: AtomicBool = AtomicBool::new(false);
static FLAGS: AtomicU64 = AtomicU64::new(0);
static PIPE: OnceLock<(OwnedFd, OwnedFd)> = OnceLock::new();
const WATCHED: [i32; 6] = [
    libc::SIGWINCH,
    libc::SIGTSTP,
    libc::SIGCONT,
    libc::SIGTERM,
    libc::SIGHUP,
    libc::SIGINT,
];

extern "C" fn notify(signal: i32) {
    FLAGS.fetch_or(1 << signal, Ordering::Relaxed);
    if let Some((_, write)) = PIPE.get() {
        // SAFETY: the process-lifetime pipe remains open; write is signal-safe and nonblocking.
        unsafe {
            libc::write(write.as_raw_fd(), b"!".as_ptr().cast(), 1);
        }
    }
}

pub(crate) struct Signals {
    old: Vec<(i32, libc::sigaction)>,
}

impl Signals {
    pub(crate) fn install() -> Result<Self> {
        if ACTIVE.swap(true, Ordering::SeqCst) {
            return Err(Error::new("TerminalAlreadyOwned"));
        }
        let mut guard = Self { old: Vec::new() };
        if PIPE.get().is_none() {
            let pipe = pipe()?;
            let _ = PIPE.set(pipe);
        }
        guard.take();
        for signal in WATCHED {
            // SAFETY: all-zero sigaction is initialized further before use.
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            action.sa_sigaction = notify as *const () as usize;
            // SAFETY: pointers refer to writable sigaction and mask storage.
            unsafe {
                libc::sigemptyset(&mut action.sa_mask);
            }
            let mut old = action;
            // SAFETY: installs a signal-safe handler and saves the previous disposition.
            if unsafe { libc::sigaction(signal, &action, &mut old) } < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            guard.old.push((signal, old));
        }
        Ok(guard)
    }

    pub(crate) fn fd(&self) -> RawFd {
        PIPE.get().expect("installed signal pipe").0.as_raw_fd()
    }

    /// The signals that came since they were last taken.
    pub(crate) fn take(&self) -> u64 {
        self.drain();
        FLAGS.swap(0, Ordering::SeqCst)
    }

    /// The signals that came, left to be taken: only their wake is used up.
    pub(crate) fn peek(&self) -> u64 {
        self.drain();
        FLAGS.load(Ordering::SeqCst)
    }

    fn drain(&self) {
        let mut bytes = [0u8; 64];
        for _ in 0..8 {
            // SAFETY: pipe is live, nonblocking, and bytes is writable.
            if unsafe { libc::read(self.fd(), bytes.as_mut_ptr().cast(), bytes.len()) } <= 0 {
                break;
            }
        }
    }

    /// Drops `signals` that came and were not taken: they were answered.
    pub(crate) fn forget(&self, signals: &[i32]) {
        let mask = signals.iter().fold(0u64, |mask, signal| mask | 1 << signal);

        FLAGS.fetch_and(!mask, Ordering::SeqCst);
    }

    pub(crate) fn restore(&mut self) {
        for (signal, old) in self.old.drain(..).rev() {
            // SAFETY: old is the saved disposition of this signal.
            unsafe {
                libc::sigaction(signal, &old, std::ptr::null_mut());
            }
        }
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        self.restore();
        let flags = if PIPE.get().is_some() { self.take() } else { 0 };
        ACTIVE.store(false, Ordering::SeqCst);
        for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
            if has(flags, signal) {
                // SAFETY: the tty guard restored first; forward any signal not dispatched by wait.
                unsafe {
                    libc::raise(signal);
                }
            }
        }
    }
}

fn pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1; 2];
    // SAFETY: fds has room for the two returned descriptors.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: pipe returned two fresh descriptors owned only here.
    let pair = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [pair.0.as_raw_fd(), pair.1.as_raw_fd()] {
        // SAFETY: both descriptors are live, and these commands take integer flags.
        if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0
            // SAFETY: same live descriptor; mark it close-on-exec.
            || unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(pair)
}

pub(crate) fn has(flags: u64, signal: i32) -> bool {
    flags & (1 << signal) != 0
}
