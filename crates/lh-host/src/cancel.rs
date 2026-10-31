//! Cooperative cancellation while the process owns work. Prompts use OS defaults.
use lh_core::error::{Error, Result};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};

pub type Flag = AtomicBool;
pub static CANCELLED: Flag = Flag::new(false);
static RECEIVED: AtomicU8 = AtomicU8::new(0);
/// The wake pipe a caught signal pokes, or -1.
static WAKE: AtomicI32 = AtomicI32::new(-1);

/// A caught signal also pokes this wake pipe (`clock::Wake::fd`), so a loop
/// sleeping until its next due moment sees it at once.
pub fn wake_on_signal(fd: std::os::fd::RawFd) {
    WAKE.store(fd, Ordering::Release);
}

pub fn check(flag: &Flag) -> Result<()> {
    if flag.load(Ordering::Relaxed) {
        Err(Error::new(Error::CANCELLED))
    } else {
        Ok(())
    }
}

/// Our handler for one signal until drop, which restores the one before it.
struct Swap {
    signal: libc::c_int,
    previous: libc::sigaction,
}
impl Swap {
    fn install(signal: libc::c_int, handler: extern "C" fn(libc::c_int)) -> Result<Self> {
        // SAFETY: sigaction is plain C storage; empty mask and a signal-safe handler.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            let mut previous = std::mem::zeroed();
            action.sa_sigaction = handler as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(signal, &action, &mut previous) != 0 {
                return Err(Error::new("SignalSetup"));
            }
            Ok(Self { signal, previous })
        }
    }
}
impl Drop for Swap {
    fn drop(&mut self) {
        // SAFETY: restore the exact action captured by install.
        unsafe {
            libc::sigaction(self.signal, &self.previous, std::ptr::null_mut());
        }
    }
}

/// Ctrl-C, SIGTERM, and SIGHUP set [`CANCELLED`]. Frontends distinguish an
/// explicit command cancellation from a terminal hangup, which only detaches
/// a shared view. The authority's own signal handler still stops its owners.
pub struct Signals {
    _interrupt: Swap,
    _terminate: Swap,
    _hangup: Swap,
}
extern "C" fn on_signal(signal: libc::c_int) {
    RECEIVED.fetch_or(
        if signal == libc::SIGHUP { 2 } else { 1 },
        Ordering::Release,
    );
    CANCELLED.store(true, Ordering::Release);
    crate::clock::poke(WAKE.load(Ordering::Acquire));
}
/// A one-shot caller can request cancellation on INT/TERM, but a HUP alone
/// means its terminal disappeared. Remember both if signals interleave.
pub fn requested() -> bool {
    CANCELLED.load(Ordering::Acquire) && RECEIVED.load(Ordering::Acquire) & 1 != 0
}
impl Signals {
    pub fn install() -> Result<Self> {
        RECEIVED.store(0, Ordering::Relaxed);
        CANCELLED.store(false, Ordering::Relaxed);
        Ok(Self {
            _interrupt: Swap::install(libc::SIGINT, on_signal)?,
            _terminate: Swap::install(libc::SIGTERM, on_signal)?,
            _hangup: Swap::install(libc::SIGHUP, on_signal)?,
        })
    }
}

/// While a child program owns the terminal, Ctrl-C is its alone. The handler
/// is not inherited: exec resets caught signals to their defaults.
pub struct Lent {
    _interrupt: Swap,
}
extern "C" fn ignore(_: libc::c_int) {}
impl Lent {
    pub fn install() -> Result<Self> {
        Ok(Self {
            _interrupt: Swap::install(libc::SIGINT, ignore)?,
        })
    }
}
