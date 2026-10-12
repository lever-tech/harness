//! Cooperative cancellation while the process owns work. Prompts use OS defaults.
use crate::error::{Error, Result};
use std::sync::atomic::{AtomicBool, Ordering};

pub type Flag = AtomicBool;
pub static CANCELLED: Flag = Flag::new(false);

pub fn check(flag: &Flag) -> Result<()> {
    if flag.load(Ordering::Relaxed) {
        Err(Error::new("Cancelled"))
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

/// Ctrl-C, SIGTERM, and SIGHUP set [`CANCELLED`]. A closed terminal or a
/// killed tmux pane hangs up: the turn stops its command and ends its log.
pub struct Signals {
    _interrupt: Swap,
    _terminate: Swap,
    _hangup: Swap,
}
extern "C" fn on_signal(_: libc::c_int) {
    CANCELLED.store(true, Ordering::Relaxed);
}
impl Signals {
    pub fn install() -> Result<Self> {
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
