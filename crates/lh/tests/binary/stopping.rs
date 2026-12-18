//! A signal that ends `lh run`, and the test that ends it: the turn the session
//! says it took is the run's to stop before any record of it has come, a run
//! the person's own signal ended leaves as a cancellation, a continue the
//! session refused stops nothing of anyone else's, and a run a killed test
//! started ends with it, waiting for a bound nobody moves.
use crate::{daemon::Owner, gated_provider::Provider, scripted::chat};
use lh_testkit::{default_shell, profile, sh, single, tempdir, until, write};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    thread,
    time::Duration,
};

const REFUSAL: &[u8] =
    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";

/// A profile whose model is the provider at `url`, and a shell a session made
/// here can run.
fn settings(root: &Path, url: &str) {
    let mut one = profile("m", url);
    one["shells"] = default_shell(sh());

    write(&root.join("config.json"), single(one));
}

/// The file the way of a blind run makes when its continue goes up.
const WENT: &str = "continue.went";

/// The directory
/// [`a_test_whose_run_waits_on_a_bound_nobody_moves`] is told to start its run
/// in, as the fake MCP server is told its log: without one, that test does
/// nothing.
const ORPHANED_BY: &str = "LH_TEST_ORPHAN";
/// Where that test says the pid of the run it started, under [`ORPHANED_BY`].
const ORPHANED: &str = "orphaned.pid";

/// The command `--host` takes to reach the owner of `state`, with every
/// message it sends back that holds one of `dropped` dropped: the run hears
/// only what the test leaves it to hear. A continue it sends is noted by the
/// file [`WENT`] in `root`, so the test knows the request is on its way before
/// it signals the run.
fn blind(root: &Path, state: &Path, dropped: &[&str]) -> String {
    let patterns: Vec<String> = dropped.iter().map(|held| format!("*'{held}'*")).collect();
    let script = root.join("blind.sh");
    let text = format!(
        r#"#!/bin/sh
while read -r line; do
case "$line" in
*'"type":"continue"'*) : > '{went}' ;;
esac
printf '%s\n' "$line"
done | {pipe} | {{
while read -r line; do
case "$line" in
{patterns}) ;;
*) printf '%s\n' "$line" ;;
esac
done
}}
"#,
        went = root.join(WENT).display(),
        pipe = crate::reach(state),
        patterns = patterns.join("|"),
    );
    fs::write(&script, text).unwrap();

    format!("sh '{}'", script.display())
}

/// A run of `words` in the owner of `state`, on a thread: the test drives the
/// model while the run goes on.
fn running(state: &Path, root: &Path, words: &[&str]) -> thread::JoinHandle<std::process::Output> {
    let mut command = crate::lh(root);
    command.args(["run", "--state-dir"]);
    command.arg(state).args(words);

    thread::spawn(move || crate::command::output(&mut command))
}

/// The id of the session a run of a new one named, apart from its reply.
fn named(output: &std::process::Output) -> String {
    let said = String::from_utf8(output.stderr.clone()).unwrap();
    let session = (said.lines())
        .find_map(|line| line.strip_prefix("session "))
        .unwrap_or_else(|| panic!("the run named no session: {said}"));

    session.to_owned()
}

/// The log of `session` under `state`.
fn log(state: &Path, session: &str) -> PathBuf {
    state.join("sessions").join(session).join("log.jsonl")
}

/// The one session the owner of `state` holds, once its log is there.
fn only_session(state: &Path) -> Option<String> {
    let found: Vec<String> = (fs::read_dir(state.join("sessions")).ok()?)
        .flatten()
        .filter(|entry| entry.path().join("log.jsonl").is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();

    match found.as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    }
}

/// The records the log at `path` holds as this reads them: a line still being
/// written is no record yet.
fn so_far(path: &Path) -> Vec<serde_json::Value> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };

    (text.lines())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// How many records of the log at `path` are of `kind`.
fn counted(path: &Path, kind: &str) -> usize {
    (so_far(path).iter())
        .filter(|record| record["type"] == kind)
        .count()
}

/// How many turns of the log at `path` ended `outcome`.
fn ended(path: &Path, outcome: &str) -> usize {
    (so_far(path).iter())
        .filter(|record| record["type"] == "done" && record["outcome"] == outcome)
        .count()
}

/// Whether the process `pid` is there and still running: one a reaper has yet
/// to wait for answers `kill` like any other, and nothing can signal it, so
/// what waits for a process to be gone reads its state where the kernel keeps
/// it. A system without `/proc` gives only the signal's own answer.
fn alive(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 asks about a process and signals nothing.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return true;
    };
    // `pid (comm) state ...`, and the name is the one field that may hold a
    // space or a bracket: the state follows the last of them.
    let after = stat.rsplit_once(')').map(|(_, after)| after);

    !matches!(
        after.and_then(|after| after.trim_start().chars().next()),
        Some('Z')
    )
}

/// The pid the shell at `path` wrote, once the file holds a whole one: the
/// name is made before the number is written, so a file that is there may be
/// empty still.
fn pid_of(path: &Path) -> Option<libc::pid_t> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// The shell a turn began, killed however the test ends: an assertion that
/// fails before the turn's own end has killed it must not leave it sleeping.
struct Shell(libc::pid_t);

impl Drop for Shell {
    fn drop(&mut self) {
        if !alive(self.0) {
            return;
        }
        // SAFETY: the pid this test read from the shell's own file. A shell
        // the turn ended is gone, and one that is not is the test's to end.
        unsafe { libc::kill(self.0, libc::SIGKILL) };
    }
}

/// The signal `signal` sent to `child`, as a terminal sends one to the run.
fn signal(child: &std::process::Child, signal: libc::c_int) {
    // SAFETY: the live, unreaped child this test spawned.
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, signal) }, 0);
}

/// What `child` leaves with once the test clock is past the bound a stop no
/// turn answers has. The clock is moved from the poll, so a run slow to fold
/// its signal is waited for rather than guessed at.
fn bound(root: &Path, child: &mut std::process::Child) -> Option<i32> {
    let mut code = None;
    let left = until(|| {
        lh_testkit::advance(root, Duration::from_secs(1));
        code = child.try_wait().unwrap().and_then(|status| status.code());
        code.is_some()
    });
    assert!(left, "the run waited past the bound");

    code
}

/// What `child` said, once it has left.
fn said(child: &mut std::process::Child) -> String {
    let mut said = String::new();
    child
        .stderr
        .take()
        .expect("the run's stderr is a pipe")
        .read_to_string(&mut said)
        .unwrap();

    said
}

/// A session whose one turn failed, for a continue to go on with.
fn failed_turn(provider: &Provider, state: &Path, root: &Path) -> String {
    let first = running(
        state,
        root,
        &["--session", "new", "--prompt", "go", "--auto"],
    );
    provider.arrived(0);
    provider.reply();
    let failed = lh_testkit::joined(first);
    assert!(!failed.status.success(), "the turn failed");

    named(&failed)
}

#[test]
fn a_signal_stops_the_turn_a_continue_began_before_the_run_saw_it() {
    let root = tempdir();
    let turned = root.path().join("shell.pid");
    let command = format!("echo $$ > '{}' && exec sleep 300", turned.display());
    let provider = Provider::start(vec![REFUSAL.to_vec(), chat(Some(&command), "")]);
    settings(root.path(), &provider.url());
    let (owner, connection) = Owner::start(root.path());
    drop(connection);
    let session = failed_turn(&provider, &owner.state, root.path());

    // The run hears the session's word that it took the continue, and no
    // record at all: one record dropped from the middle of the stream is a
    // gap the run refuses, and the record that a turn began is the one that
    // would tell it what to stop.
    let host = blind(root.path(), &owner.state, &[r#""type":"event""#]);
    let mut command = crate::lh(root.path());
    command.args(["run", "--session", &session, "--continue", "--host", &host]);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut client = command.spawn().unwrap();

    provider.arrived(1);
    provider.reply();
    let mut pid = None;
    assert!(
        until(|| {
            pid = pid_of(&turned);
            pid.is_some()
        }),
        "the turn's shell never began: the continue took no turn"
    );
    let shell = Shell(pid.unwrap());

    // The signal comes at the earliest point there is: the run has folded no
    // record of the turn, and the turn is running a child of its own.
    signal(&client, libc::SIGINT);

    let log = log(&owner.state, &session);
    let stopped = until(|| ended(&log, "cancelled") == 1);
    let gone = until(|| !alive(shell.0));
    assert!(stopped, "the signal left the turn running");
    assert!(gone, "a child of the turn outlived it");

    // Nothing was told the run how the turn ended: the bound a stop no turn
    // answers has is what ends it, and the person's signal leaves as any
    // cancellation does.
    let code = bound(root.path(), &mut client);
    let said = said(&mut client);
    assert_eq!(code, Some(130), "{said}");
    assert!(said.contains("asked to stop"), "{said}");
}

#[test]
fn a_prompt_run_ends_as_a_cancellation_when_its_turn_never_says_it_ended() {
    let root = tempdir();
    let provider = Provider::start(vec![chat(None, "never sent")]);
    settings(root.path(), &provider.url());
    let (owner, connection) = Owner::start(root.path());
    drop(connection);

    // The one message the run is left without is its turn's end, the last
    // record the turn writes: a record dropped from the middle of the stream
    // is a gap the run names and leaves on, and this one no record follows.
    let host = blind(root.path(), &owner.state, &[r#""outcome":"cancelled""#]);
    let mut command = crate::lh(root.path());
    command.args(["run", "--session", "new", "--prompt", "go", "--host", &host]);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut client = command.spawn().unwrap();

    provider.arrived(0);
    signal(&client, libc::SIGINT);

    let mut session = None;
    assert!(
        until(|| {
            session = only_session(&owner.state);
            session.is_some()
        }),
        "the run made no session"
    );
    let log = log(&owner.state, &session.unwrap());
    assert!(
        until(|| ended(&log, "cancelled") == 1),
        "the turn the prompt began was not stopped"
    );

    let code = bound(root.path(), &mut client);
    let said = said(&mut client);
    assert_eq!(code, Some(130), "{said}");
    assert!(said.contains("asked to stop"), "{said}");
    assert_eq!(counted(&log, "input"), 1, "one prompt, one turn");
}

#[test]
fn a_second_signal_leaves_the_run_at_the_bound() {
    let root = tempdir();
    let provider = Provider::start(vec![REFUSAL.to_vec(), chat(None, "never sent")]);
    settings(root.path(), &provider.url());
    let (owner, connection) = Owner::start(root.path());
    drop(connection);
    let session = failed_turn(&provider, &owner.state, root.path());

    let host = blind(root.path(), &owner.state, &[r#""type":"event""#]);
    let mut command = crate::lh(root.path());
    command.args(["run", "--session", &session, "--continue", "--host", &host]);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut client = command.spawn().unwrap();

    provider.arrived(1);
    signal(&client, libc::SIGINT);

    // The stop went in, and the turn ended: the run is stopping, and waits
    // for an end it is never told of.
    let log = log(&owner.state, &session);
    assert!(
        until(|| ended(&log, "cancelled") == 1),
        "the turn was not stopped"
    );

    // A second signal is no more than the first to `lh run`: it leaves at the
    // bound, as a cancellation, rather than forcing its way out.
    signal(&client, libc::SIGINT);
    let code = bound(root.path(), &mut client);
    let said = said(&mut client);
    assert_eq!(code, Some(130), "{said}");
    assert!(said.contains("asked to stop"), "{said}");
}

#[test]
fn a_continue_the_owner_says_nothing_of_leaves_the_run_at_the_bound() {
    let root = tempdir();
    let provider = Provider::start(vec![REFUSAL.to_vec(), chat(None, "never sent")]);
    settings(root.path(), &provider.url());
    let (owner, connection) = Owner::start(root.path());
    drop(connection);
    let session = failed_turn(&provider, &owner.state, root.path());

    // The owner takes the request and says nothing of it: no word that the
    // turn began, and no record of it either.
    let host = blind(
        root.path(),
        &owner.state,
        &[r#""type":"event""#, r#""type":"done""#],
    );
    let mut command = crate::lh(root.path());
    command.args(["run", "--session", &session, "--continue", "--host", &host]);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut client = command.spawn().unwrap();
    let went = root.path().join(WENT);
    assert!(until(|| went.is_file()), "the run never asked to go on");

    provider.arrived(1);
    signal(&client, libc::SIGINT);

    // No turn is named to this run, so no stop of its goes in: the turn it
    // began is still the session's to run when the run leaves.
    let log = log(&owner.state, &session);
    let code = bound(root.path(), &mut client);
    let said = said(&mut client);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("no stop went in"), "{said}");
    assert_eq!(counted(&log, "started"), 2, "the continued turn began");
    assert_eq!(counted(&log, "done"), 1, "and nothing has ended it");
}

#[test]
fn a_refused_continue_stops_no_turn_another_client_runs() {
    let root = tempdir();
    let provider = Provider::start(vec![REFUSAL.to_vec(), chat(None, "A")]);
    settings(root.path(), &provider.url());
    let (owner, connection) = Owner::start(root.path());
    drop(connection);
    let session = failed_turn(&provider, &owner.state, root.path());

    // Another client takes the session's turn, and the model is with it.
    let holder = running(
        &owner.state,
        root.path(),
        &["--session", &session, "--continue"],
    );
    provider.arrived(1);

    // A second client asks to go on with the same session and hears nothing
    // of the refusal: the signal is the one thing it has to go by, and it
    // comes once the request is on its way.
    let host = blind(
        root.path(),
        &owner.state,
        &[r#""type":"event""#, r#""type":"failed""#],
    );
    let mut command = crate::lh(root.path());
    command.args(["run", "--session", &session, "--continue", "--host", &host]);
    command.stdout(Stdio::null()).stderr(Stdio::piped());
    let mut refused = command.spawn().unwrap();
    let went = root.path().join(WENT);
    assert!(
        until(|| went.is_file()),
        "the refused run never asked to go on"
    );
    signal(&refused, libc::SIGINT);

    // The turn the other client runs is nobody else's to end: the model's
    // answer reaches it, and the session says the turn completed.
    provider.reply();
    let output = lh_testkit::joined(holder);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "A\n");

    let log = log(&owner.state, &session);
    assert_eq!(ended(&log, "completed"), 1);
    assert_eq!(
        ended(&log, "cancelled"),
        0,
        "the signal stopped a turn of nobody's"
    );

    // The run that was refused, and heard nothing of it, has no stop to send
    // and no word to go by: the bound ends it, and it says no stop went in.
    let code = bound(root.path(), &mut refused);
    let said = said(&mut refused);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("no stop went in"), "{said}");
}

/// The test a killed run is left behind by: given the directory in
/// [`ORPHANED_BY`], it starts a daemon and a run of a new session through a
/// blind host, says the run's pid in that directory's [`ORPHANED`], and waits
/// for ever — the turn's request is at a provider that answers nothing, and
/// the bound on the wait is the test clock, which nobody moves from there on.
/// Without the directory it is a test that does nothing, as the fake MCP
/// server is.
#[test]
fn a_test_whose_run_waits_on_a_bound_nobody_moves() {
    let Some(root) = std::env::var_os(ORPHANED_BY) else {
        return;
    };
    let root = PathBuf::from(root);
    let provider = Provider::start(vec![chat(None, "never sent")]);
    settings(&root, &provider.url());
    let (owner, connection) = Owner::start(&root);
    drop(connection);
    let host = blind(&root, &owner.state, &[r#""type":"done""#]);
    let mut command = crate::lh(&root);
    command
        .args(["run", "--session", "new", "--prompt", "go", "--host"])
        .arg(&host)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let run = command.spawn().unwrap();
    // The request is at the provider and stays there: the run waits on the
    // answer with the bound the clock gives it, and the test is done moving
    // that clock.
    provider.arrived(0);
    fs::write(root.join(ORPHANED), run.id().to_string()).unwrap();

    loop {
        thread::park();
    }
}

/// A run that waits on a bound nobody moves ends with the test that started
/// it: a test killed whole reaches no cleanup of its own, and neither the run
/// nor the daemon it is a client of may outlive it.
///
/// Linux only: what ends the run is the parent-death signal
/// [`lh_testkit::spawn`] asks the kernel for, and macOS has none. There a run
/// a killed test leaves stays until the test's temporary root goes.
#[cfg(target_os = "linux")]
#[test]
fn a_run_ends_with_the_test_that_started_it() {
    let root = tempdir();
    let orphaned = root.path().join(ORPHANED);
    // A test of this suite, run again as the test that starts the run: its
    // own process is what the run is started by, and what goes.
    let mut parent = std::process::Command::new(std::env::current_exe().unwrap());
    parent
        .args([
            "--exact",
            "stopping::a_test_whose_run_waits_on_a_bound_nobody_moves",
        ])
        .env(ORPHANED_BY, root.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut parent = lh_testkit::spawn(&mut parent).unwrap();
    let mut run = None;
    assert!(
        until(|| {
            run = pid_of(&orphaned);
            run.is_some()
        }),
        "the run never began"
    );
    let run = run.unwrap();
    let socket = root.path().join("daemon/daemon.sock");
    assert!(
        lh_testkit::runtime_pid(&socket).is_some(),
        "no daemon served the run"
    );
    assert!(alive(run), "the run left before it was killed");

    // The test goes as a killed run goes: nothing of its own runs.
    // SAFETY: the unreaped child this test started, so this PID is its own.
    let killed = unsafe { libc::kill(parent.id() as libc::pid_t, libc::SIGKILL) };
    assert_eq!(killed, 0);
    parent.wait().unwrap();

    let gone = until(|| !alive(run));
    assert!(gone, "the run outlived the test that started it");
    let served = until(|| lh_testkit::runtime_pid(&socket).is_none());
    assert!(served, "the daemon outlived the test that started the run");
}
