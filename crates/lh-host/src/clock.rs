//! Time, read through one clock. A test clock stands still until its test
//! moves it, so no test waits on real time and none fails because a busy
//! machine was slow. Every time limit, delay, and timestamp reads the clock;
//! only how often a loop looks again is real time.
use crate::cancel::{self, Flag};
use lh_core::error::Result;
use lh_core::{Moment, Wall};
use std::{
    fs,
    os::fd::RawFd,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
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
    /// The most the file said. A write caught halfway reads as no move.
    moved: AtomicU64,
    /// Sleeps and [`Clock::advance`] calls.
    slept: AtomicU64,
}

impl Clock {
    /// The system's clock, or the test clock whose file `LH_CLOCK` names.
    pub fn from_env() -> Self {
        match std::env::var_os(VARIABLE) {
            Some(path) => Self::test(Some(path.into())),
            None => Self::default(),
        }
    }
    /// A clock that stands at [`TEST_START_MS`] until the number of
    /// milliseconds in `file` grows, the program sleeps, or a test calls
    /// [`advance`](Self::advance).
    pub fn test(file: Option<PathBuf>) -> Self {
        Self {
            origin: Instant::now(),
            test: Some(Arc::new(Test {
                start: Instant::now(),
                file,
                moved: AtomicU64::new(0),
                slept: AtomicU64::new(0),
            })),
        }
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
    /// The time since `then`, a time this clock gave.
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
    /// Moves a test clock forward by `duration`.
    pub fn advance(&self, duration: Duration) {
        let test = self.test.as_ref().expect("a test clock");
        test.slept.fetch_add(millis(duration), Ordering::Relaxed);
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

impl Test {
    fn elapsed_ms(&self) -> u64 {
        let read = (self.file.as_ref())
            .and_then(|file| fs::read_to_string(file).ok())
            .and_then(|text| text.trim().parse().ok());
        if let Some(moved) = read {
            self.moved.fetch_max(moved, Ordering::Relaxed);
        }
        let moved = self.moved.load(Ordering::Relaxed);
        moved.saturating_add(self.slept.load(Ordering::Relaxed))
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

    /// Outside this file, program code in this crate and in `lh` reads no
    /// time but the clock's, and sleeps only to look again in a loop that
    /// waits for a lock or output.
    #[test]
    fn only_the_clock_reads_real_time() {
        let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
        let roots = ["crates/lh-host/src", "src"].map(|dir| root.join(dir));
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
                if !name.ends_with(".rs") || name == "crates/lh-host/src/clock.rs" {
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
            ("crates/lh-host/src/file.rs", "thread::sleep", 1),
            ("crates/lh-host/src/session/journal.rs", "thread::sleep", 1),
        ];
        assert_eq!(
            found,
            polls.map(|(name, call, count)| (name.to_owned(), call, count))
        );
    }
}
