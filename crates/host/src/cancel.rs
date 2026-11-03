//! Cooperative cancellation while the process owns work. Prompts use OS defaults.
use crate::clock::Wake;
use lh_core::error::{Error, Result};
use std::{
    os::fd::RawFd,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering},
    },
};

/// Cooperative cancellation with a lazy, level-readable event. Merely
/// constructing or checking a flag allocates no descriptors. Cancelling it is
/// signal-safe: atomics and, after registration, a nonblocking write. Reset is
/// an owner operation outside signal handlers; it waits for in-flight publishers.
pub struct Flag {
    cancelled: AtomicBool,
    write: AtomicI32,
    publishers: AtomicUsize,
    wake: OnceLock<Arc<Wake>>,
}
impl Default for Flag {
    fn default() -> Self {
        Self::new(false)
    }
}
impl Flag {
    pub const fn new(cancelled: bool) -> Self {
        Self {
            cancelled: AtomicBool::new(cancelled),
            write: AtomicI32::new(-1),
            publishers: AtomicUsize::new(0),
            wake: OnceLock::new(),
        }
    }
    pub fn load(&self, ordering: Ordering) -> bool {
        self.cancelled.load(ordering)
    }
    pub fn store(&self, cancelled: bool, _ordering: Ordering) {
        if !cancelled {
            self.reset(|| {});
            return;
        }
        let _publication = self.publication();
        // Strengthen publication so registration and cancellation cannot both
        // miss the other store. The signal path reads only atomics, not the
        // allocating/initializing OnceLock.
        self.cancelled.store(true, Ordering::SeqCst);
        let write = self.write.load(Ordering::SeqCst);
        if write >= 0 {
            crate::clock::poke(write);
        }
    }
    fn publication(&self) -> Publication<'_> {
        self.publishers.fetch_add(1, Ordering::SeqCst);
        Publication(&self.publishers)
    }
    fn reset(&self, published: impl FnOnce()) {
        self.cancelled.store(false, Ordering::SeqCst);
        published();
        // An older true publication may have stored its boolean but not yet
        // written its byte. Do not clear until all such publications finish.
        // New cancellations may enter freely (including signal handlers).
        while self.publishers.load(Ordering::SeqCst) != 0 {
            std::thread::yield_now();
        }
        // Reset's own possible re-publication must also finish before a
        // concurrent later reset retires the event.
        let _publication = self.publication();
        if let Some(wake) = self.wake.get() {
            wake.clear();
            if self.cancelled.load(Ordering::SeqCst) {
                wake.poke();
            }
        }
    }
    /// Register before the final cancellation check. Never read/drain this fd:
    /// every subscriber must observe cancellation, including later waiters.
    pub fn wake_fd(&self) -> Result<RawFd> {
        if self.wake.get().is_none() {
            let _ = self.wake.set(Wake::new()?);
        }
        let wake = self.wake.get().expect("registered cancellation wake");
        // Paired SeqCst publications guarantee that cancellation either sees
        // the descriptor or this check sees cancellation, never neither.
        let _publication = self.publication();
        self.write.store(wake.fd(), Ordering::SeqCst);
        if self.cancelled.load(Ordering::SeqCst) {
            wake.poke();
        }
        Ok(wake.read_fd())
    }
}
/// A publisher holds no lock and never waits. Reset can retire a cancelled
/// level only after every preceding possible write has completed.
struct Publication<'a>(&'a AtomicUsize);
impl Drop for Publication<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
pub static CANCELLED: Flag = Flag::new(false);
/// HUP sets the low bit; each INT/TERM adds 2.
static RECEIVED: AtomicU32 = AtomicU32::new(0);
/// The wake pipe a caught signal pokes, or -1.
static WAKE: AtomicI32 = AtomicI32::new(-1);
/// The wake pipe a terminal resize pokes, or -1.
static RESIZE: AtomicI32 = AtomicI32::new(-1);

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
    fn install(
        signal: libc::c_int,
        handler: extern "C" fn(libc::c_int),
        flags: libc::c_int,
    ) -> Result<Self> {
        // SAFETY: sigaction is plain C storage; empty mask and a signal-safe handler.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            let mut previous = std::mem::zeroed();
            action.sa_sigaction = handler as *const () as usize;
            action.sa_flags = flags;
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
    if signal == libc::SIGHUP {
        RECEIVED.fetch_or(1, Ordering::Release);
    } else {
        RECEIVED.fetch_add(2, Ordering::Release);
    }
    CANCELLED.store(true, Ordering::Release);
    crate::clock::poke(WAKE.load(Ordering::Acquire));
}
/// A one-shot caller can request cancellation on INT/TERM, but a HUP alone
/// means its terminal disappeared. Remember both if signals interleave.
pub fn requested() -> bool {
    CANCELLED.load(Ordering::Acquire) && requests() > 0
}
/// How many INT/TERM signals asked to cancel: a second cancel also stops
/// the children a first one left running.
pub fn requests() -> u32 {
    RECEIVED.load(Ordering::Acquire) >> 1
}
impl Signals {
    pub fn install() -> Result<Self> {
        RECEIVED.store(0, Ordering::Relaxed);
        CANCELLED.store(false, Ordering::Relaxed);
        Ok(Self {
            _interrupt: Swap::install(libc::SIGINT, on_signal, 0)?,
            _terminate: Swap::install(libc::SIGTERM, on_signal, 0)?,
            _hangup: Swap::install(libc::SIGHUP, on_signal, 0)?,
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
            _interrupt: Swap::install(libc::SIGINT, ignore, 0)?,
        })
    }
}

/// While held, a terminal resize pokes a wake pipe (`clock::Wake::fd`), so a
/// view that sleeps until something happens redraws at the new size. Other
/// system calls the resize interrupts restart.
pub struct Resize {
    _resize: Swap,
}
static RESIZED: AtomicBool = AtomicBool::new(false);
/// Consume the SIGWINCH notification, without polling the terminal size.
pub fn take_resize() -> bool {
    RESIZED.swap(false, Ordering::AcqRel)
}
extern "C" fn on_resize(_: libc::c_int) {
    RESIZED.store(true, Ordering::Release);
    crate::clock::poke(RESIZE.load(Ordering::Acquire));
}
impl Resize {
    pub fn install(fd: std::os::fd::RawFd) -> Result<Self> {
        RESIZE.store(fd, Ordering::Release);
        Ok(Self {
            _resize: Swap::install(libc::SIGWINCH, on_resize, libc::SA_RESTART)?,
        })
    }
}
impl Drop for Resize {
    fn drop(&mut self) {
        RESIZE.store(-1, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready(fd: RawFd) -> bool {
        let mut event = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized writable poll descriptor, no timeout.
        unsafe { libc::poll(&mut event, 1, 0) > 0 }
    }

    #[test]
    fn cancellation_event_is_lazy_sticky_and_shared_by_late_waiters() {
        let flag = Flag::new(false);
        assert!(flag.wake.get().is_none());
        flag.store(true, Ordering::Release);
        assert!(flag.wake.get().is_none(), "signal path never allocates");
        let fd = flag.wake_fd().unwrap();
        assert!(ready(fd));
        assert!(ready(fd), "one subscriber cannot consume another's wake");
        assert_eq!(flag.wake_fd().unwrap(), fd);
        assert!(ready(fd), "late subscribers see the same cancellation");
        flag.store(false, Ordering::Release);
        assert!(!ready(fd));
        assert!(!flag.load(Ordering::Acquire));
        flag.store(true, Ordering::Release);
        assert!(ready(fd));
    }

    #[test]
    fn reset_retires_delayed_store_and_registration_publications() {
        for registration in [false, true] {
            let flag = Flag::new(false);
            let fd = flag.wake_fd().unwrap();
            let publication = flag.publication();
            flag.cancelled.store(true, Ordering::SeqCst);
            let (started, resetting) = std::sync::mpsc::sync_channel(1);
            let (finished, reset) = std::sync::mpsc::sync_channel(1);
            std::thread::scope(|scope| {
                let flag = &flag;
                scope.spawn(move || {
                    flag.reset(|| started.send(()).unwrap());
                    finished.send(()).unwrap();
                });
                resetting.recv_timeout(lh_testkit::HANG).unwrap();
                assert!(!flag.load(Ordering::Acquire));
                assert!(matches!(
                    reset.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Empty)
                ));
                // Resume exactly the obsolete byte publication: either a true
                // store or registration that already observed true.
                let write = if registration {
                    flag.wake.get().unwrap().fd()
                } else {
                    flag.write.load(Ordering::SeqCst)
                };
                crate::clock::poke(write);
                drop(publication);
                reset.recv_timeout(lh_testkit::HANG).unwrap();
                assert!(
                    !ready(fd),
                    "retired publication left false cancellation readable"
                );
            });
        }
    }

    #[test]
    fn concurrent_registration_and_cancellation_cannot_lose_the_event() {
        for cancelled_first in [false, true] {
            let flag = Flag::default();
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                let ready = &barrier;
                let flag = &flag;
                if cancelled_first {
                    flag.store(true, Ordering::Release);
                }
                let setter = scope.spawn(move || {
                    ready.wait();
                    flag.store(true, Ordering::Release);
                });
                barrier.wait();
                let fd = flag.wake_fd().unwrap();
                setter.join().unwrap();
                assert!(flag.load(Ordering::Acquire));
                assert!(self::ready(fd));
            });
        }
    }
}
