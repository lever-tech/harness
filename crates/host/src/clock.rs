//! Time, read through one clock. A test clock stands still until its test
//! moves it, so no test waits on real time and none fails because a busy
//! machine was slow. Every time limit, delay, and timestamp reads the clock;
//! only how often a loop looks again is real time.
use crate::cancel::{self, Flag};
use lh_core::error::Result;
use lh_core::lock;
use lh_core::{Moment, Wall};
use std::{
    fs,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Names the file of the test clock a binary runs on.
pub const VARIABLE: &str = "LH_CLOCK";
/// The wall time a test clock starts at, in Unix milliseconds:
/// 2023-11-14 22:13:20 UTC.
pub const TEST_START_MS: u64 = 1_700_000_000_000;

/// The system's clock, or a test clock.
#[derive(Clone)]
pub struct Clock {
    /// Where this clock's portable marks start, so a `Moment` is a number and
    /// not an `Instant` no core type may hold.
    origin: Instant,
    test: Option<Arc<Test>>,
}
impl Default for Clock {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
            test: None,
        }
    }
}

/// Stands at its start plus what its test moved it and what the program
/// slept.
struct Test {
    start: Instant,
    /// Holds how many milliseconds the test moved the clock.
    file: Option<PathBuf>,
    time: Mutex<TestTime>,
}
#[derive(Default)]
struct TestTime {
    /// The most the file said. A write caught halfway reads as no move.
    moved: u64,
    /// Sleeps and explicit advances, serialized with absolute deadlines.
    slept: u64,
}

impl Clock {
    /// The system's clock, or the test clock whose file `LH_CLOCK` names.
    pub fn from_env() -> Self {
        match std::env::var_os(VARIABLE) {
            Some(path) => Self::test(Some(path.into())),
            None => Self::default(),
        }
    }
    /// A clock that stands at [`TEST_START_MS`] until the milliseconds in
    /// `file` grow, the program sleeps, or a test calls
    /// [`advance`](Self::advance).
    pub fn test(file: Option<PathBuf>) -> Self {
        Self {
            origin: Instant::now(),
            test: Some(Arc::new(Test {
                start: Instant::now(),
                file,
                time: Mutex::new(TestTime::default()),
            })),
        }
    }
    /// Whether time passes by itself. A test clock stands until it is
    /// moved, so nothing comes due on it for a loop to wait for.
    pub fn runs(&self) -> bool {
        self.test.is_none()
    }
    pub fn now(&self) -> Instant {
        match &self.test {
            Some(test) => test.start + Duration::from_millis(test.elapsed_ms()),
            None => Instant::now(),
        }
    }
    /// This clock as the portable mark core values carry: milliseconds since
    /// the clock began, which is zero for a test clock at its start.
    pub fn moment(&self) -> Moment {
        match &self.test {
            Some(test) => Moment::from_millis(test.elapsed_ms()),
            None => Moment::from_millis(millis(self.since(self.origin))),
        }
    }
    /// The milliseconds from `moment` to now, for a mark this clock gave.
    pub fn since_moment(&self, moment: Moment) -> u64 {
        self.moment().since(moment)
    }
    /// The mark this clock had when the wall clock read `ms`: a record's own
    /// timestamp, so a view can time a turn another process started.
    pub fn moment_of_wall(&self, ms: u64) -> Moment {
        let behind = self.wall_ms().saturating_sub(ms);
        Moment::from_millis(self.moment().millis().saturating_sub(behind))
    }
    /// The time from `moment` to now, for what a view shows: the same count
    /// as [`since_moment`](Self::since_moment), as a duration.
    pub fn elapsed(&self, moment: Moment) -> Duration {
        Duration::from_millis(self.since_moment(moment))
    }
    /// The mark for a time this clock gave, for state that keeps marks where
    /// it once kept instants. `moment_at(now())` is `moment()`.
    pub fn moment_at(&self, at: Instant) -> Moment {
        let elapsed = match &self.test {
            Some(test) => at.saturating_duration_since(test.start),
            None => at.saturating_duration_since(self.origin),
        };
        Moment::from_millis(millis(elapsed))
    }
    /// The wall clock as the portable value a session header or a `done`
    /// carries.
    pub fn wall(&self) -> Wall {
        Wall::from_millis(self.wall_ms())
    }
    pub fn since(&self, then: Instant) -> Duration {
        self.now().saturating_duration_since(then)
    }
    /// The wall time in Unix milliseconds; 0 if the system's clock is
    /// before 1970.
    pub fn wall_ms(&self) -> u64 {
        match &self.test {
            Some(test) => TEST_START_MS.saturating_add(test.elapsed_ms()),
            None => SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, millis),
        }
    }
    /// Waits `duration`, ending early with `Cancelled` once `flag` is set.
    /// A test clock moves forward by it at once.
    pub fn sleep(&self, flag: &Flag, duration: Duration) -> Result<()> {
        cancel::check(flag)?;
        if self.test.is_some() {
            self.advance(duration);
            return Ok(());
        }
        let end = Instant::now() + duration;
        loop {
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(());
            }
            std::thread::sleep(remaining.min(Duration::from_millis(5)));
            cancel::check(flag)?;
        }
    }
    /// Waits as [`Clock::sleep`] does, but a system clock's wait ends as soon
    /// as `fd` has input or hung up: a reader wakes on its data, not on its
    /// next look.
    pub fn readable(&self, flag: &Flag, fd: RawFd, duration: Duration) -> Result<()> {
        cancel::check(flag)?;
        if self.test.is_some() {
            self.advance(duration);
            return Ok(());
        }
        let end = Instant::now() + duration;
        loop {
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() || readable(fd, remaining.min(Duration::from_millis(5))) {
                return Ok(());
            }
            cancel::check(flag)?;
        }
    }
    /// Wait for a concrete native event or an optional absolute deadline.
    /// A test deadline advances deterministically, but an already-ready wake
    /// wins without advancing time. An untimed wait never invents a timer.
    pub fn wait_on(&self, wake: &Wake, others: &[RawFd], until: Option<Moment>) -> bool {
        if self.test.is_some()
            && let Some(until) = until
        {
            if !wake.ready_on(others) {
                self.test.as_ref().expect("test clock").advance_to(until);
            }
            return wake.wait_on(others, Some(Duration::ZERO));
        }
        wake.wait_on(
            others,
            until.map(|until| Duration::from_millis(until.since(self.moment()))),
        )
    }
    /// `wait_on`, for an event another process or thread makes, such as a
    /// child's completion: even a test clock gives it the real time its
    /// deadline leaves, and moves to the deadline only when neither `others`
    /// nor a poke of `wake` came.
    pub fn wait_real_on(&self, wake: &Wake, others: &[RawFd], until: Option<Moment>) {
        let left = until.map(|until| Duration::from_millis(until.since(self.moment())));
        let woken = wake.poll(others, left).is_some();
        if !woken && let (Some(test), Some(until)) = (&self.test, until) {
            test.advance_to(until);
        }
    }
    /// Waits for `until` through `wait`, which says whether something woke
    /// it first. A test clock never waits: unless woken already, it moves to
    /// `until` at once.
    pub fn wait_until(&self, until: Moment, wait: impl FnOnce(Duration) -> bool) {
        match &self.test {
            Some(test) => {
                if !wait(Duration::ZERO) {
                    test.advance_to(until);
                }
            }
            None => {
                wait(Duration::from_millis(until.since(self.moment())));
            }
        }
    }

    pub fn advance(&self, duration: Duration) {
        let test = self.test.as_ref().expect("a test clock");
        let mut time = test.time();
        time.slept = time.slept.saturating_add(millis(duration));
    }
}

/// Whether `fd` has input, or hung up, within `wait` of real time.
pub fn readable(fd: RawFd, wait: Duration) -> bool {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = wait.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
    // SAFETY: one initialized pollfd for a descriptor the caller holds open.
    unsafe { libc::poll(&mut poll, 1, millis) > 0 }
}

/// A self-pipe: any thread pokes it, and one loop sleeps on it beside the
/// descriptor it serves until the next due moment, so an idle loop never
/// wakes without a cause. A signal handler may poke it too.
pub struct Wake {
    read: OwnedFd,
    write: OwnedFd,
}
impl Wake {
    pub fn new() -> Result<Arc<Self>> {
        let mut fds = [0; 2];
        // SAFETY: pipe fills two descriptors on success, which are owned below.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: both descriptors were just created and are owned here only.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        for fd in [read.as_raw_fd(), write.as_raw_fd()] {
            // SAFETY: fcntl on a live descriptor this value owns.
            if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            // SAFETY: descriptor is still live and solely owned here.
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        Ok(Arc::new(Self { read, write }))
    }
    /// Wakes the loop; a full pipe already will.
    pub fn poke(&self) {
        poke(self.write.as_raw_fd());
    }
    /// The end a signal handler writes to.
    pub fn fd(&self) -> RawFd {
        self.write.as_raw_fd()
    }
    /// Borrow the read endpoint without consuming its event. Cancellation
    /// exposes this endpoint as a level event to multiple independent waiters.
    pub(crate) fn read_fd(&self) -> RawFd {
        self.read.as_raw_fd()
    }
    pub(crate) fn clear(&self) {
        let mut bytes = [0u8; 64];
        loop {
            // SAFETY: owned nonblocking descriptor and a writable local buffer.
            let n = unsafe {
                libc::read(
                    self.read.as_raw_fd(),
                    bytes.as_mut_ptr().cast(),
                    bytes.len(),
                )
            };
            if n > 0 {
                continue;
            }
            if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
    }
    fn ready_on(&self, others: &[RawFd]) -> bool {
        let mut fds: Vec<_> = std::iter::once(self.read.as_raw_fd())
            .chain(others.iter().copied())
            .map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        // SAFETY: initialized writable poll descriptors; zero-time readiness.
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 0) > 0 }
    }
    /// Sleeps until poked, `other` has input, or `wait` passes (`None`:
    /// until either). True when `other` has input.
    pub fn wait(&self, other: Option<RawFd>, wait: Option<Duration>) -> bool {
        self.wait_on(&other.into_iter().collect::<Vec<_>>(), wait)
    }
    /// Sleep on native event sources as well as this wake pipe. No worker or
    /// periodic timer is needed for filesystem lifecycle notifications.
    pub fn wait_on(&self, others: &[RawFd], wait: Option<Duration>) -> bool {
        self.poll(others, wait) == Some(true)
    }
    /// `wait_on`, telling a timeout (`None`) from a wake: `Some(true)` when
    /// `others` has input, `Some(false)` when only this pipe was poked.
    fn poll(&self, others: &[RawFd], wait: Option<Duration>) -> Option<bool> {
        let mut fds: Vec<_> = std::iter::once(self.read.as_raw_fd())
            .chain(others.iter().copied())
            .map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        let millis = wait.map_or(-1, |wait| {
            wait.as_millis().clamp(0, i32::MAX as u128) as libc::c_int
        });
        // SAFETY: initialized writable pollfds, with their exact count.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, millis) };
        // An interrupted poll is a wake, not a timeout: its caller looks again.
        if ready == 0 {
            return None;
        }
        if ready > 0 && fds[0].revents != 0 {
            self.clear();
        }
        Some(ready > 0 && fds[1..].iter().any(|fd| fd.revents != 0))
    }
}
/// Writes one byte to a wake pipe; this is async-signal-safe.
pub fn poke(fd: RawFd) {
    // Signal handlers may interrupt a syscall just before its caller reads
    // errno. A full/invalid wake pipe must not replace that syscall's error.
    #[cfg(target_os = "macos")]
    // SAFETY: libc returns this thread's valid errno storage.
    let errno = unsafe { libc::__error() };
    #[cfg(target_os = "linux")]
    // SAFETY: libc returns this thread's valid errno storage.
    let errno = unsafe { libc::__errno_location() };
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    // SAFETY: errno points to this thread's live storage.
    let saved_errno = unsafe { *errno };
    loop {
        // SAFETY: write of one byte from a static buffer to a descriptor that
        // is either live or negative, which write refuses.
        let n = unsafe { libc::write(fd, b"w".as_ptr().cast(), 1) };
        if n >= 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            break;
        }
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    // SAFETY: restore only this thread's errno, including from a signal handler.
    unsafe {
        *errno = saved_errno;
    }
}

impl Test {
    fn time(&self) -> MutexGuard<'_, TestTime> {
        let read = self
            .file
            .as_ref()
            .and_then(|file| fs::read_to_string(file).ok())
            .and_then(|text| text.trim().parse::<u64>().ok());
        let mut time = lock(&self.time);
        if let Some(moved) = read {
            time.moved = time.moved.max(moved);
        }
        time
    }
    fn elapsed_ms(&self) -> u64 {
        let time = self.time();
        time.moved.saturating_add(time.slept)
    }
    fn advance_to(&self, until: Moment) {
        let mut time = self.time();
        time.slept = time.slept.max(until.millis().saturating_sub(time.moved));
    }
}

fn millis(duration: Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_testkit::tempdir;
    use std::path::Path;

    #[test]
    fn a_test_clock_moves_only_when_told() {
        let dir = tempdir();
        let file = dir.path().join("clock");
        let clock = Clock::test(Some(file.clone()));
        let start = clock.now();
        assert_eq!(clock.wall_ms(), TEST_START_MS);
        // An hour of sleep takes no time, and cancellation still counts.
        clock
            .sleep(&Flag::new(false), Duration::from_secs(3600))
            .unwrap();
        let error = clock.sleep(&Flag::new(true), Duration::from_secs(1));
        assert_eq!(error.unwrap_err().name(), "Cancelled");
        assert_eq!(clock.since(start), Duration::from_secs(3600));
        // The file moves it; a half-written or smaller number does not.
        fs::write(&file, "1500\n").unwrap();
        assert_eq!(clock.since(start), Duration::from_millis(3_601_500));
        for text in ["", "15", "x"] {
            fs::write(&file, text).unwrap();
            assert_eq!(clock.since(start), Duration::from_millis(3_601_500));
        }
        clock.advance(Duration::from_millis(500));
        assert_eq!(clock.wall_ms(), TEST_START_MS + 3_602_000);
        // Copies share one time.
        assert_eq!(clock.clone().since(start), Duration::from_millis(3_602_000));
    }

    #[test]
    fn native_event_deadlines_use_the_supplied_clock_without_periodic_ticks() {
        let clock = Clock::test(None);
        let wake = Wake::new().unwrap();
        assert!(!clock.wait_on(&wake, &[], Some(Moment::from_millis(2_000))));
        assert_eq!(clock.moment(), Moment::from_millis(2_000));
        wake.poke();
        assert!(!clock.wait_on(&wake, &[], Some(Moment::from_millis(4_000))));
        assert_eq!(
            clock.moment(),
            Moment::from_millis(2_000),
            "ready wake wins"
        );
        let cancelled = Flag::new(true);
        let fd = cancelled.wake_fd().unwrap();
        assert!(clock.wait_on(&wake, &[fd], Some(Moment::from_millis(4_000))));
        assert_eq!(clock.moment(), Moment::from_millis(2_000));
        assert!(clock.wait_on(&wake, &[fd], None));
        assert_eq!(
            clock.moment(),
            Moment::from_millis(2_000),
            "untimed waits do not advance"
        );
    }

    /// A poke is something that came: a real wait it ends must not move a
    /// test clock to its deadline, or a child still stopping looks late.
    #[test]
    fn a_poked_real_wait_keeps_the_test_clock() {
        let clock = Clock::test(None);
        let wake = Wake::new().unwrap();
        wake.poke();
        clock.wait_real_on(&wake, &[], Some(Moment::from_millis(2_000)));
        assert_eq!(clock.moment(), Moment::from_millis(0));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn signal_pokes_preserve_the_interrupted_syscalls_errno() {
        #[cfg(target_os = "macos")]
        // SAFETY: libc returns this test thread's errno storage.
        let errno = unsafe { libc::__error() };
        #[cfg(target_os = "linux")]
        // SAFETY: libc returns this test thread's errno storage.
        let errno = unsafe { libc::__errno_location() };
        let wake = Wake::new().unwrap();
        for fd in [-1, wake.fd()] {
            for expected in [libc::EINTR, libc::EAGAIN] {
                // SAFETY: only this test thread's errno is changed.
                unsafe {
                    *errno = expected;
                }
                poke(fd);
                // SAFETY: the same thread-local storage remains valid.
                assert_eq!(unsafe { *errno }, expected);
            }
        }
    }

    #[test]
    fn concurrent_absolute_waits_advance_shared_time_only_to_their_deadline() {
        let clock = Clock::test(None);
        let barrier = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                let clock = clock.clone();
                let barrier = &barrier;
                scope.spawn(move || {
                    let wake = Wake::new().unwrap();
                    barrier.wait();
                    assert!(!clock.wait_on(&wake, &[], Some(Moment::from_millis(2_000))));
                });
            }
            barrier.wait();
        });
        assert_eq!(clock.moment(), Moment::from_millis(2_000));
        clock.advance(Duration::from_millis(7));
        assert_eq!(clock.moment(), Moment::from_millis(2_007));
        let wake = Wake::new().unwrap();
        assert!(!clock.wait_on(&wake, &[], Some(Moment::from_millis(2_000))));
        assert_eq!(
            clock.moment(),
            Moment::from_millis(2_007),
            "no backwards advance"
        );
    }

    /// Outside this file, program code in this crate and in `lh` reads no
    /// time but the clock's, and sleeps only to look again in a loop that
    /// waits for a lock or output.
    #[test]
    fn only_the_clock_reads_real_time() {
        let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
        let roots = ["crates/host/src", "crates/lh/src"].map(|dir| root.join(dir));
        let (mut dirs, mut found) = (roots.to_vec(), Vec::new());
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let name = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned();
                if !name.ends_with(".rs") || name == "crates/host/src/clock.rs" {
                    continue;
                }
                let text = fs::read_to_string(&path).unwrap();
                // Unit tests come last, in `mod tests`.
                let code = text.split("#[cfg(test)]\nmod tests").next().unwrap();
                for call in [
                    "Instant::now",
                    "SystemTime::now",
                    ".elapsed()",
                    "thread::sleep",
                ] {
                    let count = code.matches(call).count();
                    if count > 0 {
                        found.push((name.clone(), call, count));
                    }
                }
            }
        }
        found.sort();
        let polls = [
            ("crates/host/src/file.rs", "thread::sleep", 1),
            ("crates/host/src/session/journal.rs", "thread::sleep", 1),
        ];
        assert_eq!(
            found,
            polls.map(|(name, call, count)| (name.to_owned(), call, count))
        );
    }
}
