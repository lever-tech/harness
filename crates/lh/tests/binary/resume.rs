//! `lh run` over a connection that goes away and comes back: the turn it
//! already has is the turn it follows, the answer is printed once, and a run
//! that cannot come back says what it found instead.
use crate::{gated_provider::Provider, scripted::chat};
use lh_testkit::{default_shell, profile, sh, single, tempdir, until, write};
use serde_json::Value;
use std::{
    ffi::CString,
    fs::{OpenOptions, read_dir, read_to_string},
    io::Read,
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::PoisonError,
    thread,
    time::Duration,
};

/// A profile whose model is the provider at `url`, and a shell a session
/// made here can run, where every lh of `root` finds it: the client's, and
/// the owner's the client starts.
fn settings(root: &Path, url: &str) {
    let mut one = profile("m", url);
    one["shells"] = default_shell(sh());
    let path = root.join("config/lh/config.yaml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();

    write(&path, single(one));
}

/// The peer of the owner of `state`, as this build reaches it: what `--host`
/// runs as its connection.
fn pipe(state: &Path) -> String {
    let binary = std::env::var("LH_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_lh").into());

    format!("'{binary}' pipe --state-dir '{}'", state.display())
}

/// The command `--host` takes to reach the owner of `state`: the first
/// connection says which process carries it, and carries it until the test
/// kills that process; every later one runs `later`.
fn way(root: &Path, state: &Path, later: &str) -> String {
    let used = root.join("way-used");
    let carried = root.join("way-pid");
    let script = root.join("way.sh");
    let text = format!(
        r#"#!/bin/sh
if [ ! -e '{used}' ]; then
: > '{used}'
echo $$ > '{carried}'
exec {pipe}
fi
{later}
"#,
        used = used.display(),
        carried = carried.display(),
        pipe = pipe(state),
    );
    std::fs::write(&script, text).unwrap();

    format!("sh '{}'", script.display())
}

/// Kills the process that carries the run's first connection, once it is
/// there: the run is left with no way to its owner, and its turn goes on.
fn cut(root: &Path) {
    let named = root.join("way-pid");
    let mut carried = None;
    assert!(
        until(|| {
            carried = read_to_string(&named)
                .ok()
                .and_then(|text| text.trim().parse::<i32>().ok());
            carried.is_some()
        }),
        "the process the way named"
    );
    // SAFETY: the live same-user process the way script named.
    assert_eq!(unsafe { libc::kill(carried.unwrap(), libc::SIGKILL) }, 0);
}

/// The command `--host` takes the second time: it waits on `gate` until the
/// test lets it go, and only then reaches the owner of `state`.
fn back(state: &Path, gate: &Path) -> String {
    format!(
        "read _ < '{gate}'\nexec {pipe}\n",
        gate = gate.display(),
        pipe = pipe(state),
    )
}

/// A pipe nobody has written yet: a command reading it waits, with no time
/// passing.
fn gate(path: &Path) {
    let named = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: a NUL-terminated path this test owns, to a name not there yet.
    assert_eq!(unsafe { libc::mkfifo(named.as_ptr(), 0o600) }, 0);
}

/// Lets the command reading `path` go on, once it is reading.
fn release(path: &Path) {
    let went = until(|| {
        OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .is_ok()
    });

    assert!(went, "nothing read {}", path.display());
}

/// `lh run` of one prompt, in a session made for it, as a client with nobody
/// at the terminal. The way to the owner is always named, so the owner this
/// run reaches is the run's own: through `--host`, or the state beside it.
fn run(root: &Path, host: Option<&str>) -> crate::command::Command {
    let mut command = crate::lh(root);
    command.args(["run", "--session", "new", "--prompt", "go", "--auto"]);
    match host {
        Some(host) => command.args(["--host", host]),
        None => command.arg("--state-dir").arg(root.join("daemon")),
    };

    command
}

/// `lh run` of one prompt, on a thread: the test drives the model while the
/// run is going on.
fn started(root: &Path, host: Option<&str>) -> thread::JoinHandle<std::process::Output> {
    let dir = root.to_owned();
    let host = host.map(str::to_owned);

    thread::spawn(move || {
        let mut command = run(&dir, host.as_deref());

        crate::command::output(&mut command)
    })
}

/// `lh run` of `prompt` on the session `id` names, on a thread: the test
/// drives the model while the run is going on.
fn following(
    root: &Path,
    host: &str,
    id: &str,
    prompt: &str,
) -> thread::JoinHandle<std::process::Output> {
    let dir = root.to_owned();
    let host = host.to_owned();
    let id = id.to_owned();
    let prompt = prompt.to_owned();

    thread::spawn(move || {
        let mut command = crate::lh(&dir);
        command.args([
            "run",
            "--session",
            &id,
            "--prompt",
            &prompt,
            "--host",
            &host,
        ]);

        crate::command::output(&mut command)
    })
}

/// `lh run` of `prompt` in a session of its own, on the thread that drives
/// the model while it goes on.
fn first(root: &Path, state: &Path, prompt: &str) -> thread::JoinHandle<std::process::Output> {
    let dir = root.to_owned();
    let state = state.to_owned();
    let prompt = prompt.to_owned();

    thread::spawn(move || {
        let mut command = crate::lh(&dir);
        command.args(["run", "--session", "new", "--prompt", &prompt, "--auto"]);
        command.arg("--state-dir").arg(&state);

        crate::command::output(&mut command)
    })
}

/// The id of the session the one log of `state` belongs to.
fn session_of(log: &Path) -> String {
    let id = log
        .parent()
        .and_then(Path::file_name)
        .expect("a log in a session's directory");

    id.to_string_lossy().into_owned()
}

/// The command `--host` takes twice: the first connection carries what this
/// run sends up to its subscription, and drops that and everything after it,
/// so the prompt never reaches the owner; the second waits on `gate` and
/// reaches the owner only when the test lets it go.
fn dropping(root: &Path, state: &Path, later: &str) -> String {
    let used = root.join("way-used");
    let script = root.join("way.sh");
    let text = format!(
        r#"#!/bin/sh
if [ ! -e '{used}' ]; then
: > '{used}'
{{ while read -r line; do
case "$line" in *'"type":"subscribe"'*) break;; esac
printf '%s\n' "$line"
done
read -r line
}} | {pipe}
exit 0
fi
{later}
"#,
        used = used.display(),
        pipe = pipe(state),
    );
    std::fs::write(&script, text).unwrap();

    format!("sh '{}'", script.display())
}

/// The log of the one session the owner of `state` holds, once it is there.
fn only_log(state: &Path) -> PathBuf {
    let found = || {
        let logs: Vec<PathBuf> = (read_dir(state.join("sessions")).ok()?)
            .flatten()
            .map(|entry| entry.path().join("log.jsonl"))
            .filter(|log| log.is_file())
            .collect();

        (logs.len() == 1).then(|| logs[0].clone())
    };
    let mut log = None;
    assert!(
        until(|| {
            log = found();
            log.is_some()
        }),
        "one session log"
    );

    log.unwrap()
}

/// What the log at `path` holds as this reads it: a line still being written
/// is no record yet.
fn so_far(path: &Path) -> Vec<Value> {
    let Ok(text) = read_to_string(path) else {
        return Vec::new();
    };

    (text.lines())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// How many records of `kind` the log at `path` holds.
fn counted(path: &Path, kind: &str) -> usize {
    let held = so_far(path);

    (held.iter())
        .filter(|record| record["type"] == kind)
        .count()
}

/// The owner these runs are clients of, started here: one lh starts for
/// itself is detached from the client that started it, and is no child of
/// this process, while one started here ends with the test. The state is the
/// one these runs name.
fn owned(root: &Path) -> crate::daemon::Owner {
    let mut command = crate::lh(root);
    command
        .args(["daemon", "--state-dir"])
        .arg(root.join("daemon"));
    let (owner, connection) = crate::daemon::Owner::launch(root, command);
    drop(connection);

    owner
}

/// Ends the owner holding `state`, whichever started it, and waits until it
/// has left: the test's own, or the one a run started when the test killed
/// the owner it had.
fn end(state: &Path) {
    let socket = state.join("daemon.sock");
    let Some(pid) = lh_testkit::runtime_pid(&socket) else {
        return;
    };
    // SAFETY: the live same-user owner of the socket this test made.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    assert!(
        until(|| lh_testkit::runtime_pid(&socket).is_none()),
        "the owner left"
    );
}

#[test]
fn a_lost_connection_mid_turn_comes_back_to_it() {
    let root = tempdir();
    let provider = Provider::start(vec![chat(None, "finished")]);
    settings(root.path(), &provider.url());
    let state = root.path().join("daemon");
    let _owner = owned(root.path());
    let again = root.path().join("again");
    gate(&again);
    let host = way(root.path(), &state, &back(&state, &again));
    let client = started(root.path(), Some(&host));

    // The prompt is in the session and the model has it: the connection that
    // carried it is killed, and the turn goes on without one.
    provider.arrived(0);
    cut(root.path());
    release(&again);
    provider.reply();

    let output = lh_testkit::joined(client);
    lh_testkit::succeeded(&output);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "finished\n");

    // The prompt went in once and one turn took it: the run came back to its
    // own, and followed no other.
    let log = only_log(&state);
    assert_eq!(counted(&log, "input"), 1);
    assert_eq!(counted(&log, "started"), 1);
    assert_eq!(counted(&log, "done"), 1);
    end(&state);
}

#[test]
fn a_turn_that_ended_while_away_is_reported_whole() {
    let root = tempdir();
    let provider = Provider::start(vec![chat(None, "finished")]);
    settings(root.path(), &provider.url());
    let state = root.path().join("daemon");
    let _owner = owned(root.path());
    let again = root.path().join("again");
    gate(&again);
    let host = way(root.path(), &state, &back(&state, &again));
    let client = started(root.path(), Some(&host));

    // The turn ends while the run is away from the session, and the run is
    // not let back until its log holds the end.
    provider.arrived(0);
    cut(root.path());
    let log = only_log(&state);
    provider.reply();
    assert!(until(|| counted(&log, "done") == 1), "the turn ended");
    release(&again);

    let output = lh_testkit::joined(client);
    lh_testkit::succeeded(&output);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "finished\n");
    assert_eq!(counted(&log, "input"), 1);
    assert_eq!(counted(&log, "started"), 1);
    assert_eq!(counted(&log, "done"), 1);
    end(&state);
}

#[test]
fn the_way_back_is_bounded() {
    let root = tempdir();
    let provider = Provider::start(vec![chat(None, "finished")]);
    settings(root.path(), &provider.url());
    let state = root.path().join("daemon");
    let _owner = owned(root.path());
    let host = way(root.path(), &state, "exit 1");
    let client = started(root.path(), Some(&host));

    // The connection goes, and nothing reaches the owner again: the run
    // gives up after the attempts it may make, and says how many it made.
    provider.arrived(0);
    cut(root.path());
    let output = lh_testkit::joined(client);

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("lh: DaemonClosed"), "{stderr}");
    assert!(stderr.contains("attempts: 8"), "{stderr}");
    assert_eq!(counted(&only_log(&state), "input"), 1);
    end(&state);
}

#[test]
fn a_turn_the_owner_was_killed_in_ends_as_interrupted() {
    let root = tempdir();
    let provider = Provider::start(vec![chat(None, "finished")]);
    settings(root.path(), &provider.url());
    let state = root.path().join("daemon");
    let client = started(root.path(), None);

    // The turn is under way when the owner it runs in is killed: the session
    // is left as an open turn, which the next owner finds.
    provider.arrived(0);
    let socket = state.join("daemon.sock");
    let owner = lh_testkit::runtime_pid(&socket).expect("the owner of the run");
    // SAFETY: the live same-user owner of the socket this test made.
    assert_eq!(unsafe { libc::kill(owner, libc::SIGKILL) }, 0);

    let output = lh_testkit::joined(client);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("lh: interrupted"), "{stderr}");
    assert!(stderr.contains("--continue"), "{stderr}");

    // The turn ended as the reopening owner found it, exactly once, and this
    // run took up no other.
    let log = only_log(&state);
    let held = so_far(&log);
    let ended: Vec<&Value> = (held.iter())
        .filter(|record| record["type"] == "done")
        .collect();
    assert_eq!(ended.len(), 1, "one turn ended");
    assert_eq!(ended[0]["failure"]["error"], "Interrupted");
    assert_eq!(counted(&log, "started"), 1);
    assert_eq!(counted(&log, "input"), 1);
    end(&state);
}

#[test]
fn a_completed_turn_whose_reader_left_keeps_its_code() {
    let root = tempdir();
    let provider = Provider::start(vec![chat(None, "finished")]);
    settings(root.path(), &provider.url());
    let state = root.path().join("daemon");
    let _owner = owned(root.path());
    let mut command = run(root.path(), None);
    command.stdout(Stdio::piped()).stderr(Stdio::null());

    // The reader of the answer leaves before the turn ends, and no fork of
    // this test holds a copy of it.
    let forking = crate::FORKING
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let mut client = command.spawn().unwrap();
    drop(client.stdout.take().unwrap());
    drop(forking);

    provider.arrived(0);
    provider.reply();

    assert_eq!(lh_testkit::exited(&mut client), Some(0));
    assert_eq!(counted(&only_log(&state), "done"), 1);
    end(&state);
}

#[test]
fn another_clients_turn_ending_while_away_is_not_this_runs_end() {
    let root = tempdir();
    let provider = Provider::start(vec![chat(None, "A"), chat(None, "B")]);
    settings(root.path(), &provider.url());
    let state = root.path().join("daemon");
    let _owner = owned(root.path());
    let again = root.path().join("again");
    gate(&again);
    let host = dropping(root.path(), &state, &back(&state, &again));

    // Another client holds the session's turn, and the model is with it.
    let holder = first(root.path(), &state, "A");
    provider.arrived(0);
    let log = only_log(&state);
    let id = session_of(&log);

    // This run's prompt is lost with the connection that carried it, before
    // the owner had it: no queue entry, and no record of the log.
    let client = following(root.path(), &host, &id, "go");

    // The other client's turn ends while this run is away, and the way back
    // shows its end: the end is the other client's, and no turn took this
    // run's prompt, so the prompt goes again rather than the run ending on a
    // turn that was never its own.
    provider.reply();
    assert!(until(|| counted(&log, "done") == 1), "the turn ended");
    release(&again);
    assert!(
        until(|| counted(&log, "input") == 2),
        "the prompt goes again: another client's turn ended"
    );
    provider.arrived(1);
    provider.reply();

    // The reply this run prints is its own turn's, and it ends 0 with it.
    let output = lh_testkit::joined(client);
    lh_testkit::succeeded(&output);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "B\n",
        "the reply is this run's own"
    );

    // The other client's run kept to its own turn, and said what it got.
    let output = lh_testkit::joined(holder);
    lh_testkit::succeeded(&output);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "A\n");

    // One prompt each, and one turn each.
    assert_eq!(counted(&log, "input"), 2);
    assert_eq!(counted(&log, "done"), 2);
    end(&state);
}

#[test]
fn a_json_reader_that_left_is_no_failure() {
    let root = tempdir();
    let provider = Provider::start(vec![chat(None, "finished")]);
    settings(root.path(), &provider.url());
    let state = root.path().join("daemon");
    let _owner = owned(root.path());
    let mut command = run(root.path(), None);
    command.args(["--json"]);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());

    // The messages of the session's making reach a reader that is there, and
    // no fork of this test holds a copy of it.
    let forking = crate::FORKING
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let mut client = command.spawn().unwrap();
    drop(forking);
    provider.arrived(0);

    // The reader goes while the turn runs: this run has no one left to tell.
    drop(client.stdout.take().unwrap());
    provider.reply();

    // A reader that left is no failure, and no I/O error either: the run says
    // nothing of one, and the turn it began is the session's to finish.
    let code = lh_testkit::exited(&mut client);
    let mut said = String::new();
    client
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();

    assert_eq!(code, Some(130), "the run leaves where nothing is printed");
    assert_eq!(said, "", "a reader that left is not a failure");
    let log = only_log(&state);
    assert!(
        until(|| so_far(&log)
            .iter()
            .any(|record| record["type"] == "done" && record["outcome"] == "completed")),
        "the accepted turn finished without its view"
    );
    end(&state);
}

#[test]
fn a_turn_over_its_time_is_stopped_and_named() {
    let root = tempdir();
    let provider = Provider::start(vec![chat(None, "finished")]);
    settings(root.path(), &provider.url());
    let state = root.path().join("daemon");
    let _owner = owned(root.path());
    let mut command = run(root.path(), None);
    command.args(["--timeout", "1"]);
    let client = thread::spawn(move || crate::command::output(&mut command));

    // The model holds the answer, so nothing but its time can end the turn.
    provider.arrived(0);
    lh_testkit::advance(root.path(), Duration::from_secs(2));

    let output = lh_testkit::joined(client);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("over its 1 s"), "{stderr}");

    // The turn was asked to stop, as a signal asks it: the model's socket
    // goes with the request.
    provider.expect_closed();
    end(&state);
}
