use super::*;
use lh_testkit::{TempDir, die_with_parent, joined, mcp_command, tempdir, until};
use std::{fs, os::unix::net::UnixListener};

pub(crate) struct Fixture {
    dir: TempDir,
    pub(crate) clock: Clock,
}
impl Fixture {
    pub(crate) fn new() -> Self {
        Self {
            dir: tempdir(),
            clock: Clock::test(None),
        }
    }
    pub(crate) fn command(&self) -> Command {
        let root = self.dir.path();
        // Reuse the shipped self-test wrapper: libtest's own stdout is
        // discarded, while fd 3 keeps MCP's protocol pipe open.
        let words = mcp_command(
            "executor::escaped_leader::leader",
            &root.join("leader"),
            &root.join("clock"),
            "",
        );
        let mut command = Command::new(&words[0]);
        command.args(&words[1..]).env_clear().current_dir(root);
        for name in [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
        ] {
            command.env(name, root);
        }
        command
    }
    fn release(&self) {
        // Only this fixture's child listens here. Never signal a PID
        // read from a file; release also makes a broken cleanup joinable.
        let _ = UnixStream::connect(self.dir.path().join("leader.sock"));
    }
    pub(crate) fn finish<T>(&self, worker: thread::JoinHandle<T>, stop: impl FnOnce()) -> T {
        let mut pid = None;
        let _ = until(|| {
            pid = fs::read_to_string(self.dir.path().join("leader"))
                .ok()
                .and_then(|text| text.trim().parse::<libc::pid_t>().ok());
            pid.is_some() || worker.is_finished()
        });
        stop();
        let stopped = until(|| worker.is_finished());
        self.release();
        let result = joined(worker);
        let pid = pid.expect("the owned leader never escaped into the parent group");
        assert!(stopped, "cleanup waited on an escaped live leader");
        let mut status = 0;
        // SAFETY: nonblocking reap query for this fixture's owned child,
        // already cleaned by the production worker; no signal is sent.
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        let error = std::io::Error::last_os_error();
        assert_eq!(waited, -1, "the leader was not reaped");
        assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
        result
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.release();
    }
}

#[test]
fn leader() {
    let Some(ready) = std::env::var_os("LH_TEST_MCP") else {
        return;
    };
    // A killed test run reaches no cleanup of its own: this leader ends with
    // the test that started it, whose socket it would otherwise hold open.
    die_with_parent();
    let ready = std::path::PathBuf::from(ready);
    // SAFETY: this process is the synthetic owned child. It changes only
    // its own group, within the session inherited from its direct parent.
    unsafe {
        let group = libc::getpgid(libc::getppid());
        assert!(group > 0);
        assert_eq!(libc::setpgid(0, group), 0);
        assert_eq!(libc::getpgrp(), group);
    }
    let release = UnixListener::bind(ready.with_extension("sock")).unwrap();
    let next = ready.with_extension("next");
    fs::write(&next, std::process::id().to_string()).unwrap();
    fs::rename(next, ready).unwrap();
    let _ = release.accept().unwrap();
}

#[test]
fn timeout_and_cancellation_kill_the_escaped_leader_not_its_new_group() {
    for cancelled in [false, true] {
        let fixture = Fixture::new();
        let command = fixture.command();
        let clock = fixture.clock.clone();
        let flag = Arc::new(Flag::new(false));
        let worker_flag = flag.clone();
        // SAFETY: getpgrp reads this test process's unchanged group ID.
        let group = unsafe { libc::getpgrp() };
        let worker = thread::spawn(move || {
            supervise(
                (command, None),
                Streams::Merged,
                &mut std::io::sink(),
                (1024, 1024),
                Duration::from_secs(60),
                &worker_flag,
                &clock,
            )
        });
        let run = fixture.finish(worker, || match cancelled {
            true => flag.store(true, std::sync::atomic::Ordering::Release),
            false => fixture.clock.advance(Duration::from_secs(60)),
        });
        let run = run.unwrap();
        let status = if cancelled {
            Status::Cancelled
        } else {
            Status::Timeout
        };
        assert_eq!(run.status, status);
        assert_eq!(run.error, None);
        assert_eq!(run.exit.unwrap().signal(), Some(libc::SIGKILL));
        assert!(!run.escaped, "the owned leader's output must close");
        // SAFETY: read-only query; cleanup must not signal the joined group.
        assert_eq!(unsafe { libc::getpgrp() }, group);
    }
}
