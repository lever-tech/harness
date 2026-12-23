//! Real process ownership, detach, backfill, policy and launch races.
use lh_client::{
    mirror::{Mirror, WantStep},
    protocol::{Down, Event, Live, Offer, Up},
    record::{Outcome, Record},
};
use lh_core::{model::Effort, policy::Approval};
use lh_daemon::{
    client::{self, Connection, Launch},
    connection::PAGE_RECORDS,
};
use lh_host::{file::Directory, socket::Watch};
use lh_testkit::{
    HANG, Peer, body, call, chat, default_shell, profile, response, sh, shell_entry, single,
    tempdir, write,
};
use serde_json::json;
use std::{
    fs,
    io::Write,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Barrier, mpsc},
    thread,
};

pub(super) struct Owner {
    child: Option<lh_testkit::Child>,
    pub(super) state: PathBuf,
    /// Dropped, it stops in good order rather than being killed: one
    /// [`Self::start`] made.
    graceful: bool,
}

impl Owner {
    pub(super) fn start(root: &Path) -> (Self, Connection) {
        let mut command = crate::lh(root);
        command
            .args(["daemon", "--state-dir"])
            .arg(root.join("daemon"))
            .args(["--config", "config.json"]);
        let (mut owner, connection) = Self::launch(root, command);
        owner.graceful = true;
        (owner, connection)
    }

    pub(super) fn configured(root: &Path, config: &Path, source: &std::process::Command) -> Self {
        let mut command = crate::lh(root);
        command
            .args(["daemon", "--state-dir"])
            .arg(root.join("daemon"))
            .arg("--config")
            .arg(config);
        for (key, value) in source.get_envs() {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        Self::launch(root, command).0
    }

    pub(super) fn launch(root: &Path, mut command: crate::command::Command) -> (Self, Connection) {
        let state = root.join("daemon");
        if !state.exists() {
            Directory::create(&state).unwrap();
        }
        let child = crate::forked(command.stdout(Stdio::null()).stderr(Stdio::null()));
        let owner = Self {
            child: Some(child),
            state,
            graceful: false,
        };
        let connection = ready(&owner.state);
        (owner, connection)
    }

    pub(super) fn alive(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|child| child.try_wait().unwrap().is_none())
    }

    pub(super) fn stop(&mut self, signal: i32) {
        let child = self.child.as_ref().unwrap();
        let socket = self.state.join("daemon.sock");
        let lock = self.state.join(".daemon.lock");
        // A client may have another owner started before this one is reaped:
        // the names then belong to the newcomer, so what must be gone is
        // what this owner made, not the names themselves.
        let made = [identity(&socket), identity(&lock)];

        // SAFETY: the child is owned and unreaped, so this PID cannot be reused.
        assert_eq!(unsafe { libc::kill(child.id() as _, signal) }, 0);
        self.left();
        for (path, made) in [(&socket, made[0]), (&lock, made[1])] {
            let now = identity(path);

            assert!(
                now.is_none() || now != made,
                "{} survived the owner",
                path.display()
            );
        }
    }

    /// Waits until the owner has left, which it did in good order.
    fn left(&mut self) {
        let mut child = self.child.take().unwrap();

        assert_eq!(
            lh_testkit::exited(&mut child),
            Some(0),
            "{}",
            fs::read_to_string(self.state.join("daemon.log")).unwrap()
        );
    }
}

/// What a path names now, to tell what an owner made from what a newcomer
/// made at the same name: a reused inode number still has a new change time.
fn identity(path: &Path) -> Option<(u64, u64, i64, i64)> {
    let meta = fs::symlink_metadata(path).ok()?;

    Some((meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()))
}

impl Drop for Owner {
    fn drop(&mut self) {
        if self.graceful && self.child.is_some() && !thread::panicking() {
            self.stop(libc::SIGTERM);
        }
    }
}

fn ready(state: &Path) -> Connection {
    let path = state.join("daemon.sock");
    loop {
        let watch = Watch::paths(&[path.clone(), state.join("daemon.log")]).unwrap();
        if let Ok(connection) = client::open(&path, false) {
            return connection;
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
            // SAFETY: one live watch descriptor; this timeout diagnoses a hung setup.
            unsafe { libc::poll(&mut fd, 1, HANG.as_millis() as _) },
            1,
            "daemon never became ready"
        );
    }
}

pub(super) fn next(connection: &Connection) -> Down {
    let message = connection
        .events
        .recv_timeout(HANG)
        .expect("daemon disconnected or hung");
    let mut bytes = [0u8; 128];
    // SAFETY: owned nonblocking read endpoint and initialized writable buffer.
    unsafe {
        libc::read(
            connection.wake_fd().as_raw_fd(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        );
    }
    message
}

pub(super) fn create(connection: &mut Connection, auto: bool) -> String {
    connection
        .send(&Up::Create {
            tag: 1,
            profile: "fixture".into(),
            directory: String::new(),
            shells: Vec::new(),
            auto,
            model: None,
            effort: None,
            archived: false,
        })
        .unwrap();
    let session = loop {
        match next(connection) {
            Down::Created { session, .. } => break session,
            Down::Event { .. } | Down::Done { .. } => {}
            other => panic!("create failed: {other:?}"),
        }
    };
    connection
        .send(&Up::Subscribe {
            session: session.clone(),
            after: None,
        })
        .unwrap();
    assert!(matches!(
        next(connection),
        Down::Event {
            event: Event::Head { .. },
            ..
        }
    ));
    session
}

/// Makes a new session's log without a turn in it: a change taken is the
/// first thing written.
fn save(connection: &mut Connection, session: &str) {
    connection
        .send(&Up::Set {
            tag: 0,
            session: session.into(),
            name: Some("saved".into()),
            effort: None,
            profile: None,
            shell: None,
            switch: None,
            model: None,
            agent_model: None,
            agent_effort: None,
            agent_max: None,
        })
        .unwrap();
    loop {
        if let Down::Done { tag: 0 } = next(connection) {
            return;
        }
    }
}

pub(super) fn prompt(connection: &mut Connection, session: &str, key: u64) {
    connection
        .send(&Up::Prompt {
            tag: key,
            session: session.into(),
            key,
            text: "go".into(),
            load: Vec::new(),
            files: Vec::new(),
        })
        .unwrap();
}

pub(super) fn done(connection: &Connection, mirror: &mut Mirror) -> Outcome {
    loop {
        let Down::Event { event, .. } = next(connection) else {
            continue;
        };
        let outcome = match &event {
            Event::Record { record, .. } => match record.as_ref() {
                Record::Done(done) => Some(done.outcome),
                _ => None,
            },
            Event::Fault(error) => panic!("{error}"),
            _ => None,
        };
        mirror.apply(event, None, 0, 0);
        if let Some(outcome) = outcome {
            return outcome;
        }
    }
}

/// Waits for a roster state published by the owner, including its initial snapshot.
pub(super) fn brief(
    connection: &mut Connection,
    ready: impl Fn(&lh_client::roster::Brief) -> bool,
) -> lh_client::roster::Brief {
    connection.send(&Up::Watch).unwrap();
    loop {
        if let Down::Briefs { briefs } = next(connection)
            && let Some(brief) = briefs.into_iter().find(&ready)
        {
            return brief;
        }
    }
}

/// An owner of `root` as `settings` has it, and a connection to it.
pub(super) fn begun(root: &Path, provider: &Peer) -> (Owner, Connection) {
    settings(root, provider);
    Owner::start(root)
}

pub(super) fn settings(root: &Path, provider: &Peer) {
    let mut profile = profile("m", &provider.url);
    profile["shells"] = default_shell(sh());
    profile["policy"] = json!({"shell": ["ask .*"]});
    write(&root.join("config.json"), single(profile));
}

#[test]
fn detach_mid_turn_then_head_and_pages_join_the_done_window() {
    let root = tempdir();
    let (started, observed) = mpsc::channel();
    let (release, waiting) = mpsc::channel();
    let provider = Peer::serve(1, move |_, stream| {
        started.send(()).unwrap();
        waiting.recv_timeout(HANG).unwrap();
        stream.write_all(&response(&chat(None))).unwrap();
    });
    let (owner, mut first) = begun(root.path(), &provider);
    let session = create(&mut first, true);
    prompt(&mut first, &session, 1);
    observed.recv_timeout(HANG).unwrap();
    drop(first);
    let mut second = client::open(&owner.state.join("daemon.sock"), false).unwrap();
    second
        .send(&Up::Subscribe {
            session: session.clone(),
            after: None,
        })
        .unwrap();
    let mut mirror = Mirror::new("s");
    let Down::Event {
        event: head @ Event::Head { .. },
        ..
    } = next(&second)
    else {
        panic!("head")
    };
    mirror.apply(head, None, 0, 0);
    release.send(()).unwrap();
    assert_eq!(done(&second, &mut mirror), Outcome::Completed);
    let mut tag = 0;
    while let WantStep::Send(Up::Read { before, limit, .. }) = mirror.want(&mut tag, true) {
        second
            .send(&Up::Read {
                tag: 2,
                session: session.clone(),
                before,
                limit,
            })
            .unwrap();
        loop {
            match next(&second) {
                Down::Page { from, records, .. } => {
                    mirror.page(tag, from, records, None, 0);
                    break;
                }
                Down::Event { event, .. } => {
                    mirror.apply(event, None, 0, 0);
                }
                other => panic!("{other:?}"),
            }
        }
    }
    assert_eq!(mirror.history().first(), 0);
    assert_eq!(mirror.glance.turns, 1);
    assert!(mirror.history().whole());
    drop(second);
    assert_eq!(provider.finish().len(), 1);
}

#[test]
fn second_daemon_fails_plainly_and_missing_session_prompt_is_refused() {
    let root = tempdir();
    let provider = Peer::start(vec![]);
    let (mut owner, mut connection) = begun(root.path(), &provider);
    let duplicate = crate::command::output(
        crate::lh(root.path())
            .args(["daemon", "--state-dir"])
            .arg(&owner.state)
            .args(["--config", "config.json"]),
    );
    assert_eq!(duplicate.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("DaemonAlreadyRunning"));
    connection
        .send(&Up::Prompt {
            tag: 42,
            session: "missing".into(),
            key: 42,
            text: "must not vanish".into(),
            load: Vec::new(),
            files: Vec::new(),
        })
        .unwrap();
    assert!(matches!(next(&connection), Down::Failed { tag: 42, .. }));
    connection.send(&Up::Watch).unwrap();
    assert!(matches!(next(&connection), Down::Briefs { .. }));
    drop(connection);
    owner.stop(libc::SIGHUP);
}

#[test]
fn attended_answer_runs_the_call_but_unattended_ends_the_turn() {
    let root = tempdir();
    let provider = Peer::start(vec![
        response(&chat(Some(json!([call(0, "ask", "printf approved")])))),
        response(&chat(None)),
        response(&chat(Some(json!([call(0, "alone", "printf forbidden")])))),
    ]);
    let (mut owner, unattended) = begun(root.path(), &provider);
    let mut connection = client::open(&owner.state.join("daemon.sock"), true).unwrap();
    let session = create(&mut connection, false);
    prompt(&mut connection, &session, 1);
    loop {
        if let Down::Event {
            event: Event::Live(Live::Asked { call, .. }),
            ..
        } = next(&connection)
        {
            assert_eq!(call, "ask");
            connection
                .send(&Up::Answer {
                    session: session.clone(),
                    call,
                    approval: Approval::AllowOnce,
                    note: None,
                })
                .unwrap();
            break;
        }
    }
    assert_eq!(
        done(&connection, &mut Mirror::new("s").paged(4)),
        Outcome::Completed
    );
    drop(connection);
    let mut connection = unattended;
    let alone = create(&mut connection, false);
    prompt(&mut connection, &alone, 2);
    assert_eq!(
        done(&connection, &mut Mirror::new("s").paged(4)),
        Outcome::ApprovalRequired
    );
    drop(connection);
    owner.stop(libc::SIGINT);
    let requests = provider.finish();
    assert_eq!(requests.len(), 3);
    assert!(String::from_utf8_lossy(&requests[1].body).contains("approved"));
}

#[test]
fn a_reopened_session_goes_on_with_its_profile_as_it_is_now() {
    let root = tempdir();
    let provider = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    let (mut owner, mut connection) = begun(root.path(), &provider);
    let session = create(&mut connection, true);
    prompt(&mut connection, &session, 1);
    assert_eq!(
        done(&connection, &mut Mirror::new("s").paged(4)),
        Outcome::Completed
    );
    drop(connection);
    owner.stop(libc::SIGTERM);

    // The person edits the profile while the session rests.
    let mut profile = profile("another", &provider.url);
    profile["shells"] = default_shell(sh());
    profile["policy"] = json!({"shell": ["ask .*"]});
    write(&root.path().join("config.json"), single(profile));
    let (_owner, mut connection) = Owner::start(root.path());
    connection
        .send(&Up::Subscribe {
            session: session.clone(),
            after: None,
        })
        .unwrap();
    prompt(&mut connection, &session, 2);
    assert_eq!(
        done(&connection, &mut Mirror::new("s").paged(4)),
        Outcome::Completed
    );

    let requests = provider.finish();
    assert_eq!(body(&requests[0])["model"], "m");
    assert_eq!(body(&requests[1])["model"], "another");
}

#[test]
fn the_owner_offers_each_profile_with_what_a_session_of_it_starts_with() {
    let root = tempdir();
    let provider = Peer::start(vec![]);
    let mut profile = profile("m", &provider.url);
    profile["model"]["efforts"] = json!(["low", "high"]);
    profile["effort"] = json!("high");
    profile["model"]["compact_threshold"] = json!(8000);
    profile["shells"] = json!([shell_entry("shell", sh()), shell_entry("box", sh())]);
    write(&root.path().join("config.json"), single(profile));
    let (_owner, mut connection) = Owner::start(root.path());

    connection.send(&Up::Profiles { tag: 7 }).unwrap();
    let Down::Profiles { tag: 7, profiles } = next(&connection) else {
        panic!("no profiles");
    };

    // The efforts the profile allows, the one it runs at, the window its
    // gauge counts against and the shells its session runs through, as its
    // session's runtime states them.
    let offer = Offer {
        name: "fixture".into(),
        efforts: Some(vec![Effort::Low, Effort::High]),
        effort: Some(Effort::High),
        context_tokens: Some(8000),
        shells: vec!["shell".into(), "box".into()],
        moving_shells: Some(vec!["shell".into(), "box".into()]),
    };
    assert_eq!(profiles, [offer]);

    assert_eq!(provider.finish().len(), 0);
}

#[test]
fn the_owner_offers_the_models_its_configuration_writes_in_order() {
    let root = tempdir();
    let provider = Peer::start(vec![]);
    // Written by hand: `json!` would sort the keys, and the test is about the
    // order the file itself holds.
    let endpoint = &provider.url;
    std::fs::write(
        root.path().join("config.json"),
        format!(
            r#"{{"default": "fixture",
  "models": {{
    "small": {{"id": "small-id", "provider": {{"endpoint": "{endpoint}"}}}},
    "big": {{"id": "big-id", "provider": {{"endpoint": "{endpoint}"}}}}
  }},
  "profiles": {{"fixture": {{"model": "models/small", "shells": {shells}}}}}
}}"#,
            shells = default_shell(sh()),
        ),
    )
    .unwrap();
    let (_owner, mut connection) = Owner::start(root.path());

    connection.send(&Up::Models { tag: 9 }).unwrap();
    let Down::Models { tag: 9, models } = next(&connection) else {
        panic!("no models");
    };

    // The names the file writes, in its order, as `--model` takes them.
    assert_eq!(models, ["small", "big"]);
    assert_eq!(provider.finish().len(), 0);
}

#[test]
fn reopened_root_keeps_the_saved_attended_tree() {
    let root = tempdir();
    let provider = Peer::start(vec![
        response(&chat(Some(json!([call(
            0,
            "after-restart",
            "printf persisted"
        )])))),
        response(&chat(None)),
    ]);
    let (mut owner, connection) = begun(root.path(), &provider);
    drop(connection);
    let mut connection = client::open(&owner.state.join("daemon.sock"), true).unwrap();
    let session = create(&mut connection, false);
    save(&mut connection, &session);
    drop(connection);
    owner.stop(libc::SIGTERM);
    let (mut owner, mut connection) = Owner::start(root.path());
    connection
        .send(&Up::Subscribe {
            session: session.clone(),
            after: None,
        })
        .unwrap();
    assert!(matches!(
        next(&connection),
        Down::Event {
            event: Event::Head { .. },
            ..
        }
    ));
    prompt(&mut connection, &session, 1);
    loop {
        match next(&connection) {
            Down::Event {
                event: Event::Live(Live::Asked { call, .. }),
                ..
            } => {
                connection
                    .send(&Up::Answer {
                        session: session.clone(),
                        call,
                        approval: Approval::AllowOnce,
                        note: None,
                    })
                    .unwrap();
                break;
            }
            Down::Event {
                event: Event::Record { record, .. },
                ..
            } if matches!(record.as_ref(), Record::Done(_)) => panic!("attended was lost"),
            _ => {}
        }
    }
    assert_eq!(
        done(&connection, &mut Mirror::new("s").paged(4)),
        Outcome::Completed
    );
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 2);
}

/// How a client in this process starts the owner of `root`: the built lh
/// under the test clock, which the client says is the lh `build`.
fn launch(root: &Path, build: &str) -> Launch {
    let program = root.join("lh-launch");
    fs::write(
        &program,
        format!(
            "#!/bin/sh\nexport LH_CLOCK='{}'\nexec '{}' \"$@\"\n",
            lh_testkit::clock(root).display(),
            env!("CARGO_BIN_EXE_lh")
        ),
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();

    Launch {
        program,
        config: Some(root.join("config.json")),
        wait: HANG,
        attended: false,
        client: None,
        build: build.into(),
    }
}

#[test]
fn an_owner_nobody_uses_makes_way_for_a_client_of_another_lh() {
    let root = tempdir();
    let provider = Peer::start(vec![]);
    let (mut owner, connection) = begun(root.path(), &provider);
    let state = owner.state.clone();
    let launch = launch(root.path(), "next");
    let pid = || lh_testkit::runtime_pid(&state.join("daemon.sock")).unwrap();
    let first = pid();

    // Somebody is here: it stays, and serves the newcomer as well.
    let mut other = client::connect_or_start_with(&state, &launch).unwrap();
    other.send(&Up::Watch).unwrap();
    assert!(matches!(next(&other), Down::Briefs { .. }));
    assert_eq!(pid(), first);
    assert!(owner.alive());

    // Nobody is, once it has seen the two go: it leaves, and the client
    // starts the owner it serves from then on.
    drop(other);
    drop(connection);
    let mut other = loop {
        let other = client::connect_or_start_with(&state, &launch).unwrap();

        if pid() != first {
            break other;
        }
    };
    owner.left();
    // The owner that made way for it said why it went: the line a client
    // has the next morning for an owner it finds gone.
    let left = fs::read_to_string(state.join("daemon.log")).unwrap();
    assert!(
        left.contains("owner leaving: another lh takes over"),
        "{left}"
    );
    other.send(&Up::Watch).unwrap();
    assert!(matches!(next(&other), Down::Briefs { .. }));

    // Which is the lh that client says, and so stays for the next like it.
    let second = pid();
    drop(other);
    let other = client::connect_or_start_with(&state, &launch).unwrap();
    assert_eq!(pid(), second);
    let ready = fs::read_to_string(state.join("daemon.log")).unwrap();
    assert_eq!(ready.matches("daemon ready").count(), 2, "{ready}");

    drop(other);
    end(&state, second);
}

#[test]
fn an_owner_left_alone_leaves_after_a_rest_and_not_while_somebody_is_here() {
    let root = tempdir();
    let provider = Peer::start(vec![]);
    settings(root.path(), &provider);

    let mut command = crate::lh(root.path());
    command
        .args(["daemon", "--state-dir"])
        .arg(root.path().join("daemon"))
        .args(["--config", "config.json", "--rest", "0.05"]);
    let (mut owner, mut connection) = Owner::launch(root.path(), command);

    // Somebody is here for several rests: it stays.
    thread::sleep(std::time::Duration::from_millis(300));
    connection.send(&Up::Watch).unwrap();
    assert!(matches!(next(&connection), Down::Briefs { .. }));
    assert!(owner.alive());

    // Nobody is: it leaves in good order, and the next client starts one.
    drop(connection);
    owner.left();
    assert!(!owner.state.join("daemon.sock").exists());
}

/// A signal leaves its own name in the log, which is all a client has
/// afterwards: the owner that took it is gone by then.
#[test]
fn an_owner_ended_by_a_signal_says_which_one_in_its_log() {
    for (signal, name) in [
        (libc::SIGTERM, "SIGTERM"),
        (libc::SIGINT, "SIGINT"),
        (libc::SIGHUP, "SIGHUP"),
    ] {
        let root = tempdir();
        let provider = Peer::start(vec![]);
        let (mut owner, connection) = begun(root.path(), &provider);

        drop(connection);
        owner.stop(signal);
        let log = fs::read_to_string(owner.state.join("daemon.log")).unwrap();
        let said = format!("owner leaving: signal {name}");
        assert!(log.contains(&said), "{name}: {log}");
    }
}

/// An owner that leaves says why in its log, which is all a client has
/// afterwards: the owner itself is gone by then.
#[test]
fn an_owner_that_rests_says_in_its_log_that_it_did() {
    let root = tempdir();
    let provider = Peer::start(vec![]);
    settings(root.path(), &provider);

    let mut command = crate::lh(root.path());
    command
        .args(["daemon", "--state-dir"])
        .arg(root.path().join("daemon"))
        .args(["--config", "config.json", "--rest", "0.05"]);
    let (mut owner, connection) = Owner::launch(root.path(), command);

    // Nobody comes while it rests, so it goes, and the one line says why.
    drop(connection);
    owner.left();
    let log = fs::read_to_string(owner.state.join("daemon.log")).unwrap();
    assert!(
        log.contains("owner leaving: a rest went by with nobody here"),
        "{log}"
    );
}

#[test]
fn an_owner_leaves_when_its_socket_is_replaced_and_spares_the_replacement() {
    let root = tempdir();
    let provider = Peer::start(vec![]);
    let (mut owner, mut connection) = begun(root.path(), &provider);

    // It answers once: the watch was registered before the loop accepted.
    connection.send(&Up::Watch).unwrap();
    assert!(matches!(next(&connection), Down::Briefs { .. }));
    drop(connection);

    // Another listener takes the name in one step, so it cannot be the
    // socket this owner made: no inode is reused while it is live. What
    // stands there now is not the owner's to unlink when it leaves.
    let socket = owner.state.join("daemon.sock");
    let incoming = owner.state.join("incoming.sock");
    let replacement = std::os::unix::net::UnixListener::bind(&incoming).unwrap();
    fs::rename(&incoming, &socket).unwrap();
    let meta = fs::symlink_metadata(&socket).unwrap();
    let made = (meta.dev(), meta.ino());

    owner.left();
    let meta = fs::symlink_metadata(&socket).unwrap();
    assert_eq!(
        (meta.dev(), meta.ino()),
        made,
        "the owner unlinked a socket that is not its own"
    );
    drop(replacement);
    assert_eq!(provider.finish().len(), 0);
}

#[test]
fn simultaneous_autostart_has_one_owner_and_two_live_connections() {
    let root = tempdir();
    let provider = Peer::start(vec![]);
    settings(root.path(), &provider);
    let state = root.path().join("daemon");
    let barrier = Arc::new(Barrier::new(2));
    let clients: Vec<_> = (0..2)
        .map(|_| {
            let (state, barrier) = (state.clone(), barrier.clone());
            let launch = launch(root.path(), "");
            thread::spawn(move || {
                barrier.wait();
                client::connect_or_start_with(&state, &launch).unwrap()
            })
        })
        .collect();
    let mut clients: Vec<_> = clients.into_iter().map(lh_testkit::joined).collect();
    let pid = lh_testkit::runtime_pid(&state.join("daemon.sock")).unwrap();
    // SAFETY: getsid only queries the same-user live peer's session ID.
    assert_eq!(unsafe { libc::getsid(pid) }, pid, "launcher must detach");
    for client in &mut clients {
        client.send(&Up::Watch).unwrap();
        let down = client.events.recv_timeout(HANG).unwrap_or_else(|error| {
            panic!(
                "watch failed: {error}; owner log: {}",
                fs::read_to_string(state.join("daemon.log")).unwrap()
            );
        });
        assert!(matches!(down, Down::Briefs { .. }), "{down:?}");
    }
    assert_eq!(
        fs::read_to_string(state.join("daemon.log"))
            .unwrap()
            .matches("daemon ready")
            .count(),
        1
    );
    drop(clients);
    end(&state, pid);
}

/// Ends the owner a client started, `pid` on the socket of `state`, and
/// waits until it has left.
pub(super) fn end(state: &Path, pid: libc::pid_t) {
    let watch = Watch::paths(&[state.join(".daemon.lock")]).unwrap();
    // SAFETY: this PID was just obtained from the owned daemon socket.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);

    while state.join(".daemon.lock").exists() {
        let mut fd = libc::pollfd {
            fd: watch.fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one live watch descriptor; timeout is only a hang diagnostic.
        assert_eq!(unsafe { libc::poll(&mut fd, 1, HANG.as_millis() as _) }, 1);
    }
    assert!(!state.join("daemon.sock").exists());
}

#[test]
fn a_client_that_never_reads_cannot_delay_another_turn() {
    use lh_client::protocol::VERSION;
    use lh_core::conversation::PROMPT_LIMIT;
    use lh_daemon::socket::Client;

    let root = tempdir();
    let provider = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    let (owner, mut connection) = begun(root.path(), &provider);
    let session = create(&mut connection, true);
    connection
        .send(&Up::Prompt {
            tag: 1,
            session: session.clone(),
            key: 1,
            text: "x".repeat(PROMPT_LIMIT),
            load: Vec::new(),
            files: Vec::new(),
        })
        .unwrap();
    assert_eq!(
        done(&connection, &mut Mirror::new("s").paged(4)),
        Outcome::Completed
    );

    let directory = Directory::open(&owner.state.join("sessions").join(&session)).unwrap();
    let records = lh_daemon::log::read(&directory).unwrap();
    let from = records
        .iter()
        .position(|record| matches!(record, Record::Input(_)))
        .unwrap() as u64;
    let other = create(&mut connection, true);
    let mut blocked = Client::connect(&owner.state.join("daemon.sock"), HANG).unwrap();
    blocked
        .send(&Up::Hello {
            attended: false,
            version: VERSION,
            client: "1111111111111111".into(),
            build: String::new(),
        })
        .unwrap();

    // Never read Hello or any page. Each page includes the maximum-size
    // prompt, so the offered backlog exceeds the byte bound, not merely the
    // old message count. A stalled writer must not hold up another actor.
    for _ in 0..(2 * lh_daemon::socket::LINE_LIMIT / PROMPT_LIMIT + 16) {
        if blocked
            .send(&Up::Read {
                tag: 8,
                session: session.clone(),
                before: from + 1,
                limit: PAGE_RECORDS,
            })
            .is_err()
        {
            break;
        }
    }
    prompt(&mut connection, &other, 1);
    assert_eq!(
        done(&connection, &mut Mirror::new("s").paged(4)),
        Outcome::Completed
    );
    drop(blocked);
    assert_eq!(provider.finish().len(), 2);
}

#[test]
fn termination_stops_a_live_turn_and_syncs_its_done_before_exit() {
    let root = tempdir();
    let (started, observed) = mpsc::channel();
    let provider = Peer::serve(1, move |_, stream| {
        started.send(()).unwrap();
        stream.set_read_timeout(Some(HANG)).unwrap();
        use std::io::Read;
        let mut byte = [0];
        assert_eq!(
            stream.read(&mut byte).unwrap(),
            0,
            "owner must cancel the provider request"
        );
    });
    let (mut owner, mut connection) = begun(root.path(), &provider);
    let session = create(&mut connection, true);
    prompt(&mut connection, &session, 1);
    observed.recv_timeout(HANG).unwrap();
    owner.stop(libc::SIGTERM);
    drop(connection);
    let directory = Directory::open(&owner.state.join("sessions").join(session)).unwrap();
    let records = lh_daemon::log::read(&directory).unwrap();
    assert!(
        records.iter().any(
            |record| matches!(record, Record::Done(done) if done.outcome == Outcome::Cancelled)
        )
    );
    assert_eq!(provider.finish().len(), 1);
}

/// An unauthenticated discovery probe may leave before the accept loop runs.
#[test]
fn a_closed_probe_cannot_shut_down_existing_connections() {
    use std::os::unix::net::UnixStream;
    let root = tempdir();
    let provider = Peer::start(vec![]);
    settings(root.path(), &provider);
    let mut launch = crate::lh(root.path());
    launch
        .args(["daemon", "--state-dir"])
        .arg(root.path().join("daemon"))
        .args(["--config", "config.json"])
        .env("LH_DEBUG", "1");
    let (mut owner, mut connection) = Owner::launch(root.path(), launch);
    let pid = owner.child.as_ref().unwrap().id() as libc::pid_t;
    // SAFETY: this test owns the unreaped child. Wait only for its stop report.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
    let mut status = 0;
    assert!(lh_testkit::until(|| {
        // SAFETY: query only the stop status of this owned, unreaped child.
        unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED | libc::WNOHANG) == pid }
    }));
    assert!(libc::WIFSTOPPED(status));
    let probe = UnixStream::connect(owner.state.join("daemon.sock")).unwrap();
    drop(probe);
    // SAFETY: resume the same owned, stopped child.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
    connection.send(&Up::Watch).unwrap();
    let down = connection.events.recv_timeout(HANG);
    if down.is_err() {
        assert!(lh_testkit::until(|| !owner.alive()), "owner is still alive");
        panic!(
            "closed probe lost existing connection: {down:?}; owner log: {}",
            fs::read_to_string(owner.state.join("daemon.log")).unwrap()
        );
    }
    assert!(matches!(down.unwrap(), Down::Briefs { .. }));
}

#[test]
fn a_foreign_version_with_a_torn_tail_is_refused_without_changing_bytes() {
    let root = tempdir();
    let provider = Peer::start(vec![]);
    let (mut owner, mut connection) = begun(root.path(), &provider);
    let session = create(&mut connection, true);
    save(&mut connection, &session);
    drop(connection);
    owner.stop(libc::SIGTERM);

    let path = owner
        .state
        .join("sessions")
        .join(&session)
        .join("log.jsonl");
    let original = fs::read(&path).unwrap();
    let newline = original.iter().position(|byte| *byte == b'\n').unwrap();
    let mut header: serde_json::Value = serde_json::from_slice(&original[..newline]).unwrap();
    header["version"] = json!(lh_client::record::VERSION + 1);
    let mut foreign = serde_json::to_vec(&header).unwrap();
    foreign.extend_from_slice(&original[newline..]);
    foreign.extend_from_slice(b"{\"type\":");
    fs::write(&path, &foreign).unwrap();

    let (_owner, mut connection) = Owner::start(root.path());
    connection
        .send(&Up::Subscribe {
            session,
            after: None,
        })
        .unwrap();
    let refused = next(&connection);
    assert!(
        matches!(refused, Down::Event { event: Event::Fault(ref error), .. } if error.code == "InvalidRecord"),
        "{refused:?}"
    );
    assert_eq!(fs::read(&path).unwrap(), foreign);
    assert!(provider.finish().is_empty());
}

#[test]
fn a_run_hangup_detaches_but_interrupt_and_terminate_cancel() {
    for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
        let root = tempdir();
        let (started, observed) = mpsc::channel();
        let (release, waiting) = mpsc::channel();
        let provider = Peer::serve(1, move |_, stream| {
            started.send(()).unwrap();
            if signal == libc::SIGHUP {
                waiting.recv_timeout(HANG).unwrap();
                stream.write_all(&response(&chat(None))).unwrap();
            } else {
                use std::io::Read;
                stream.set_read_timeout(Some(HANG)).unwrap();
                assert_eq!(stream.read(&mut [0]).unwrap(), 0);
            }
        });
        settings(root.path(), &provider);
        let (mut owner, mut connection) = Owner::start(root.path());
        let session = create(&mut connection, true);
        let mut run = crate::lh(root.path());
        run.args(["run", "--state-dir"])
            .arg(&owner.state)
            .args(["--session", &session, "--prompt", "signal this work"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = crate::forked(&mut run);
        observed.recv_timeout(HANG).unwrap();

        // SAFETY: the test owns this live, unreaped run process, not the daemon.
        assert_eq!(unsafe { libc::kill(child.id() as _, signal) }, 0);
        if signal == libc::SIGHUP {
            assert_eq!(lh_testkit::exited(&mut child), Some(130));
            release.send(()).unwrap();
        }
        let expected = if signal == libc::SIGHUP {
            Outcome::Completed
        } else {
            Outcome::Cancelled
        };
        assert_eq!(done(&connection, &mut Mirror::new("s").paged(8)), expected);
        assert_eq!(lh_testkit::exited(&mut child), Some(130));
        child.wait().unwrap();
        let directory = Directory::open(&owner.state.join("sessions").join(session)).unwrap();
        let records = lh_daemon::log::read(&directory).unwrap();
        assert!(
            !records
                .iter()
                .any(|record| matches!(record, Record::Withdrawn { .. }))
        );
        assert!(owner.alive());
        drop(connection);
        assert_eq!(provider.finish().len(), 1);
    }
}

#[test]
fn startup_caps_oversized_logs_and_serves_cached_roster_immediately() {
    let root = tempdir();
    let provider = Peer::serve(1, |_, stream| {
        stream.write_all(&response(&chat(None))).unwrap();
    });
    settings(root.path(), &provider);

    // 1. Create a real session with a saved log, then stop the daemon cleanly.
    let (mut owner, mut connection) = Owner::start(root.path());
    let state = owner.state.clone();
    let session = create(&mut connection, true);
    connection
        .send(&Up::Prompt {
            tag: 1,
            session: session.clone(),
            key: 1,
            text: "first prompt".into(),
            load: Vec::new(),
            files: Vec::new(),
        })
        .unwrap();
    assert_eq!(
        done(&connection, &mut Mirror::new("s").paged(8)),
        Outcome::Completed
    );
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 1);

    // 2. Seed oversized journal.jsonl (> 16 MiB) and daemon.log (> 4 MiB).
    let state_dir = Directory::open(&state).unwrap();
    let journal_path = state.join(lh_daemon::journal::NAME);
    let padding = format!(
        r#"{{"at":1,"client":"0123456789abcdef","up":{{"type":"did","what":"{}"}}}}"#,
        "x".repeat(4000)
    ) + "\n";
    let mut big_journal = Vec::with_capacity(lh_daemon::journal::MAX_BYTES as usize + 8192);
    while (big_journal.len() as u64) <= lh_daemon::journal::MAX_BYTES {
        big_journal.extend_from_slice(padding.as_bytes());
    }
    let kept_prompt = Up::Prompt {
        tag: 1,
        session: session.clone(),
        key: 2,
        text: "kept across cap".into(),
        load: Vec::new(),
        files: Vec::new(),
    };
    let tail_line = format!(
        r#"{{"at":2,"client":"0123456789abcdef","up":{}}}"#,
        serde_json::to_string(&kept_prompt).unwrap()
    ) + "\n";
    big_journal.extend_from_slice(tail_line.as_bytes());
    lh_host::file::replace_with(&state_dir, lh_daemon::journal::NAME, &[&big_journal]).unwrap();

    let big_log = vec![b'z'; lh_daemon::socket::LOG_MAX_BYTES as usize + 128];
    lh_host::file::replace_with(&state_dir, lh_daemon::socket::LOG, &[&big_log]).unwrap();

    // 3. Cold restart: oversized logs are bounded under the lock, and Up::Watch
    //    immediately sees the session (never an empty roster) and populates `.brief`.
    let (mut owner, mut connection) = Owner::start(root.path());
    connection.send(&Up::Watch).unwrap();
    let Down::Briefs { briefs } = next(&connection) else {
        panic!("expected immediate briefs");
    };
    assert!(
        briefs.iter().any(|brief| brief.id == session),
        "expected {session} in initial briefs: {briefs:?}"
    );
    let brief_cache = state
        .join("sessions")
        .join(&session)
        .join(lh_daemon::actor::BRIEF);
    assert!(brief_cache.exists());

    // Journal was compacted to <= TAIL and retained the newest prompt.
    assert!(fs::metadata(&journal_path).unwrap().len() <= lh_daemon::journal::TAIL);
    connection.send(&Up::Recall { tag: 99 }).unwrap();
    let Down::Recall { prompts, .. } = next(&connection) else {
        panic!("expected recall");
    };
    assert_eq!(
        prompts.first().map(|prompt| prompt.text.as_str()),
        Some("kept across cap")
    );

    // daemon.log was rotated to daemon.log.1 and fresh daemon.log is small.
    let log_path = state.join(lh_daemon::socket::LOG);
    let prev_log = state.join(lh_daemon::socket::LOG_PREVIOUS);
    assert!(fs::metadata(&log_path).unwrap().len() < lh_daemon::socket::LOG_MAX_BYTES);
    assert_eq!(fs::metadata(&prev_log).unwrap().len(), big_log.len() as u64);

    drop(connection);
    owner.stop(libc::SIGTERM);

    // 4. Cached restart: Up::Watch immediately sees the session from `.brief`.
    let (_owner, mut connection) = Owner::start(root.path());
    connection.send(&Up::Watch).unwrap();
    let Down::Briefs { briefs } = next(&connection) else {
        panic!("expected immediate briefs on cached restart");
    };
    assert!(briefs.iter().any(|brief| brief.id == session));
}

#[path = "daemon/commands.rs"]
mod commands;
