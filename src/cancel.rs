//! Cooperative cancellation while the process owns work. Prompts use OS defaults.
use crate::error::{Error, Result};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

pub type Flag = AtomicBool;
pub static CANCELLED: Flag = Flag::new(false);

pub fn check(flag: &Flag) -> Result<()> {
    if flag.load(Ordering::Relaxed) {
        Err(Error::new("Cancelled"))
    } else {
        Ok(())
    }
}

pub fn sleep(flag: &Flag, duration: Duration) -> Result<()> {
    let end = Instant::now() + duration;
    loop {
        check(flag)?;
        let remaining = end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(5)));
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

/// Ctrl-C and SIGTERM set [`CANCELLED`].
pub struct Signals {
    _interrupt: Swap,
    _terminate: Swap,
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
