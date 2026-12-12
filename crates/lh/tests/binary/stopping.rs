//! `lh run --continue` and a signal: the turn the session says it took is the
//! run's to stop before any record of it has come, and a continue the session
//! refused stops nothing of anyone else's.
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

/// The command `--host` takes to reach the owner of `state`, with every
/// message it sends back whose `type` is one of `dropped` dropped: the run
/// hears only what the test leaves it to hear. A continue it sends is noted
/// by the file [`WENT`] in `root`, so the test knows the request is on its
/// way before it signals the run.
fn blind(root: &Path, state: &Path, dropped: &[&str]) -> String {
    let patterns: Vec<String> = dropped
        .iter()
        .map(|kind| format!("*'\"type\":\"{kind}\"'*"))
        .collect();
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

/// The file the way of a blind run makes when its continue goes up.
const WENT: &str = "continue.went";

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

/// How many turns of the log at `path` ended `outcome`.
fn ended(path: &Path, outcome: &str) -> usize {
    let Ok(text) = fs::read_to_string(path) else {
        return 0;
    };

    (text.lines())
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|record| record["type"] == "done" && record["outcome"] == outcome)
        .count()
}

/// Whether the process `pid` is there to be signalled.
fn alive(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 asks about a process and signals nothing.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// The signal `signal` sent to `child`, as a terminal sends one to the run.
fn signal(child: &std::process::Child, signal: libc::c_int) {
    // SAFETY: the live, unreaped child this test spawned.
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, signal) }, 0);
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
    // record of the turn that word begins.
    let host = blind(root.path(), &owner.state, &["event"]);
    let mut command = crate::lh(root.path());
    command.args(["run", "--session", &session, "--continue", "--host", &host]);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut client = command.spawn().unwrap();

    provider.arrived(1);
    provider.reply();
    assert!(
        until(|| turned.is_file()),
        "the turn's shell never began: the continue took no turn"
    );
    let pid = (fs::read_to_string(&turned).unwrap().trim())
        .parse::<libc::pid_t>()
        .unwrap();

    // The signal comes at the earliest point there is: the run has folded no
    // record of the turn, and the turn is running a child of its own.
    signal(&client, libc::SIGINT);

    let log = log(&owner.state, &session);
    let stopped = until(|| ended(&log, "cancelled") == 1);
    let gone = until(|| !alive(pid));
    if !gone {
        // SAFETY: the shell this test began, left by a turn nothing stopped.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    }
    assert!(stopped, "the signal left the turn running");
    assert!(gone, "a child of the turn outlived it");

    // Nothing was told the run how the turn ended: the bound a stop no turn
    // answers has is what ends it.
    lh_testkit::advance(root.path(), Duration::from_secs(11));
    assert_eq!(
        lh_testkit::exited(&mut client),
        Some(1),
        "a run told nothing ends at the bound"
    );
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
    let host = blind(root.path(), &owner.state, &["event", "failed"]);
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
    // and no word to go by: the bound a stop no turn answers has ends it, and
    // it says no stop went in.
    lh_testkit::advance(root.path(), Duration::from_secs(11));
    let code = lh_testkit::exited(&mut refused);
    let mut said = String::new();
    refused
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("no stop went in"), "{said}");
}
