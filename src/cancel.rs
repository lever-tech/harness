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
        Err(Error::new("Canceled"))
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

pub struct Signals {
    interrupt: libc::sigaction,
    terminate: libc::sigaction,
}
extern "C" fn on_signal(_: libc::c_int) {
    CANCELLED.store(true, Ordering::Relaxed);
}

impl Signals {
    pub fn install() -> Result<Self> {
        // SAFETY: sigaction is plain C storage; empty mask and a signal-safe handler.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            let mut interrupt = std::mem::zeroed();
            let mut terminate = std::mem::zeroed();
            action.sa_sigaction = on_signal as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            CANCELLED.store(false, Ordering::Relaxed);
            if libc::sigaction(libc::SIGINT, &action, &mut interrupt) != 0 {
                return Err(Error::new("SignalSetup"));
            }
            if libc::sigaction(libc::SIGTERM, &action, &mut terminate) != 0 {
                libc::sigaction(libc::SIGINT, &interrupt, std::ptr::null_mut());
                return Err(Error::new("SignalSetup"));
            }
            Ok(Self {
                interrupt,
                terminate,
            })
        }
    }
}
impl Drop for Signals {
    fn drop(&mut self) {
        // SAFETY: restore the exact actions captured by install; no borrowed handler state.
        unsafe {
            libc::sigaction(libc::SIGINT, &self.interrupt, std::ptr::null_mut());
            libc::sigaction(libc::SIGTERM, &self.terminate, std::ptr::null_mut());
        }
    }
}

/// While a child program owns the terminal, Ctrl-C is its alone. The handler
/// is not inherited: exec resets caught signals to their defaults.
pub struct Lent(libc::sigaction);
extern "C" fn ignore(_: libc::c_int) {}
impl Lent {
    pub fn install() -> Result<Self> {
        // SAFETY: plain C storage; empty mask and a handler that does nothing.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            let mut previous = std::mem::zeroed();
            action.sa_sigaction = ignore as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(libc::SIGINT, &action, &mut previous) != 0 {
                return Err(Error::new("SignalSetup"));
            }
            Ok(Self(previous))
        }
    }
}
impl Drop for Lent {
    fn drop(&mut self) {
        // SAFETY: restore the exact action captured by install.
        unsafe {
            libc::sigaction(libc::SIGINT, &self.0, std::ptr::null_mut());
        }
    }
}
