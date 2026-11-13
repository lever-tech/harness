//! Graceful owner shutdown must reap commands in every session it owns.
use super::*;

struct Commands(Vec<libc::pid_t>);

impl Drop for Commands {
    fn drop(&mut self) {
        for pid in &self.0 {
            // SAFETY: failure cleanup targets only the fixture's witnessed commands.
            unsafe { libc::kill(*pid, libc::SIGKILL) };
        }
    }
}

fn started(path: &Path) -> libc::pid_t {
    // The command renames a complete PID file into place. Register first,
    // then inspect it, so neither creation nor its notification can be missed.
    // Ancestor watches also see other parallel fixtures. Bound the whole
    // wait by the hang diagnostic, not by an arbitrary number of events.
    let deadline = std::time::Instant::now() + HANG;
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "command never published {}",
            path.display()
        );
        let watch = Watch::paths(&[path.to_path_buf()]).unwrap();
        if let Ok(text) = fs::read_to_string(path) {
            let pid = text.trim().parse().unwrap();
            assert!(pid > 0);
            return pid;
        }
        if !watch.valid() {
            continue;
        }
        let mut fd = libc::pollfd {
            fd: watch.fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(
            // SAFETY: one initialized descriptor for the live filesystem watch.
            unsafe {
                libc::poll(
                    &mut fd,
                    1,
                    deadline
                        .saturating_duration_since(std::time::Instant::now())
                        .as_millis()
                        .max(1) as _,
                )
            },
            1,
            "the command never published {}",
            path.display()
        );
    }
}

#[test]
fn sigterm_reaps_the_running_shell_commands_of_all_sessions() {
    let root = tempdir();
    let replies = (0..2).map(|n| {
        let command = format!("sh -c 'printf \"%s\\n\" \"$$\" > pid-{n}.next; mv pid-{n}.next pid-{n}; exec sleep 600'");
        response(&chat(Some(json!([call(0, "blocked", &command)]))))
    }).collect();
    let provider = Peer::start(replies);
    settings(root.path(), &provider);
    let (mut owner, mut connection) = Owner::start(root.path());
    let mut commands = Commands(Vec::new());
    let mut sessions = Vec::new();
    for n in 0..2 {
        let session = create(&mut connection, true, false);
        prompt(&mut connection, &session, n + 1);
        let pid = started(&root.path().join(format!("pid-{n}")));
        commands.0.push(pid);
        assert_eq!(
            // SAFETY: signal zero probes the PID just published by this command.
            unsafe { libc::kill(pid, 0) },
            0,
            "the command must be live before shutdown"
        );
        sessions.push(session);
    }

    owner.stop(libc::SIGTERM);
    while let Some(pid) = commands.0.last().copied() {
        assert!(
            lh_testkit::until(|| {
                // SAFETY: signal zero only probes a witnessed fixture PID.
                let result = unsafe { libc::kill(pid, 0) };
                result == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            }),
            "command {pid} outlived its daemon"
        );
        commands.0.pop();
    }
    for session in sessions {
        let directory = Directory::open(&owner.state.join("sessions").join(session)).unwrap();
        let records = lh_daemon::log::read(&directory).unwrap();
        assert!(
            matches!(records.last(), Some(Record::Done(done)) if done.outcome == Outcome::Cancelled)
        );
    }
    drop(connection);
    assert_eq!(provider.finish().len(), 2);
}
