//! A warm request through the real executable: the prefix the next turn
//! would send, for the least answer the wire takes, and nothing of the
//! conversation written down.
use crate::daemon::{self, Owner};
use lh_testkit::{
    HANG, Peer, body, default_shell, profile_wire, records, sh, single, tempdir, write,
};
use serde_json::{Value, json};
use std::{
    io::Write,
    path::Path,
    process::{Output, Stdio},
    sync::mpsc,
};

/// What the loopback provider answers with, usage and all: the same words
/// for a turn and for the warm that follows it.
fn reply(text: &str) -> Vec<u8> {
    crate::scripted::chat(None, text)
}

fn settings(root: &Path, provider: &Peer) {
    let mut p = profile_wire("m", &provider.url, "chat_completions");
    p["model"]["cost"] = json!({"input_usd_per_million": 1.0, "output_usd_per_million": 2.0});
    p["shells"] = default_shell(sh());
    p["policy"] = json!({"shell": ["ask .*"]});
    write(&root.join("config.json"), single(p));
}

/// `lh run` of one prompt in the session the owner holds under `id`.
fn run(root: &Path, id: &str) -> Output {
    let args = [
        "run",
        "--state-dir",
        "daemon",
        "--session",
        id,
        "--prompt",
        "go",
    ];

    super::command::output(crate::lh(root).args(args))
}

/// `lh warm`, of the session `text` names.
fn warm(root: &Path, text: &str) -> Output {
    let args = ["warm", "--state-dir", "daemon", text];

    super::command::output(crate::lh(root).args(args))
}

fn messages(body: &Value) -> Vec<Value> {
    body["messages"].as_array().unwrap().clone()
}

fn said(records: &[Value]) -> Vec<Value> {
    let said = |record: &&Value| record["type"] == "message";

    records.iter().filter(said).cloned().collect()
}

#[test]
fn a_warm_sends_the_prefix_the_next_turn_would_and_writes_only_its_exchange() {
    let provider = Peer::start(vec![reply("finished"), reply("warmed")]);
    let root = tempdir();
    settings(root.path(), &provider);
    let (mut owner, mut connection) = Owner::start(root.path());
    let session = daemon::create(&mut connection, true);

    lh_testkit::succeeded(&run(root.path(), &session));
    let log = owner
        .state
        .join("sessions")
        .join(&session)
        .join("log.jsonl");
    let before = records(&log);

    // Named as anywhere else: a unique beginning.
    let warmed = warm(root.path(), &session[..4]);
    lh_testkit::succeeded(&warmed);
    assert!(warmed.stdout.is_empty(), "{warmed:?}");

    let requests = provider.finish();
    assert_eq!(requests.len(), 2);
    let (turn, warm) = (body(&requests[0]), body(&requests[1]));

    // The prefix is the turn's, and the answer to it follows: the provider
    // finds what it kept, byte for byte.
    let (past, sent) = (messages(&turn), messages(&warm));
    assert!(sent.starts_with(&past), "{sent:?}");
    assert_eq!(sent.len(), past.len() + 1);
    assert_eq!(warm["tools"], turn["tools"]);
    // The least answer the wire takes, and no other field changed.
    assert_eq!(warm["max_tokens"], 1);
    assert_eq!(warm["model"], turn["model"]);
    assert_eq!(warm["stream"], turn["stream"]);

    // The exchange is written, and nothing of the conversation is.
    let after = records(&log);
    assert_eq!(after.len(), before.len() + 1);
    let attempt = &after[before.len()];
    assert_eq!(attempt["type"], "attempt");
    assert_eq!(attempt["http_status"], 200);
    assert!(attempt["error"].is_null());
    assert_eq!(attempt["usage"]["prompt_tokens"], 1000);
    assert_eq!(attempt["usage"]["completion_tokens"], 100);
    // 1000 prompt tokens at $1 and 100 answer tokens at $2, per million.
    let cost = attempt["cost_usd_estimate"].as_f64().unwrap();
    assert!((cost - 0.0012).abs() < 1e-9, "{cost}");

    assert_eq!(said(&after), said(&before));
    let count = |kind: &str| after.iter().filter(|record| record["type"] == kind).count();
    assert_eq!(count("started"), 1);
    assert_eq!(count("done"), 1);
    assert_eq!(count("input"), 1);

    drop(connection);
    owner.stop(libc::SIGTERM);
}

#[test]
fn a_warm_at_work_is_refused_and_sends_nothing() {
    let (at_provider, arrived) = mpsc::channel();
    let (release, freed) = mpsc::channel();
    let provider = Peer::serve(1, move |_, stream| {
        at_provider.send(()).unwrap();
        freed.recv_timeout(HANG).unwrap();
        stream.write_all(&reply("finished")).unwrap();
    });
    let root = tempdir();
    settings(root.path(), &provider);
    let (mut owner, mut connection) = Owner::start(root.path());
    let session = daemon::create(&mut connection, true);

    let args = [
        "run",
        "--state-dir",
        "daemon",
        "--session",
        &session,
        "--prompt",
        "go",
    ];
    let mut command = crate::lh(root.path());
    command
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut running = crate::forked(&mut command);
    arrived.recv_timeout(HANG).unwrap();

    let warmed = warm(root.path(), &session);
    assert_eq!(warmed.status.code(), Some(1));
    assert!(warmed.stdout.is_empty(), "{warmed:?}");
    let told = String::from_utf8(warmed.stderr).unwrap();
    assert!(
        told.starts_with("lh: SessionNotWarmed: SessionBusy"),
        "{told}"
    );

    // Nothing was sent, and nothing was written.
    let log = owner
        .state
        .join("sessions")
        .join(&session)
        .join("log.jsonl");
    assert!(
        !records(&log)
            .iter()
            .any(|record| record["type"] == "attempt")
    );

    let _ = release.send(());
    assert_eq!(lh_testkit::exited(&mut running), Some(0));
    let written = records(&log);
    assert_eq!(written.iter().filter(|r| r["type"] == "attempt").count(), 1);
    assert_eq!(provider.finish().len(), 1);

    drop(connection);
    owner.stop(libc::SIGTERM);
}
