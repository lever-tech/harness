//! A run ends with its own turn, not with the children that turn started.
use crate::daemon::Owner;
use lh_daemon::log;
use lh_host::file::Directory;
use lh_session::record::{Outcome, Record};
use lh_testkit::{HANG, Peer, chat, profile, response, tempdir, write};
use serde_json::json;
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    process::Stdio,
    sync::mpsc,
};

const RESTING: &str = "I delegated the work";
const CHILD_WORDS: &str = "private child findings available only through load";

/// The lead's run: ended with the test by the guard its child carries.
struct Run(lh_testkit::Child);

fn agent(id: &str, arguments: serde_json::Value) -> serde_json::Value {
    json!([lh_testkit::tool_call(0, id, "agent", arguments)])
}

fn records(path: &Path) -> Vec<Record> {
    log::read(&Directory::open(path).unwrap()).unwrap()
}

#[test]
fn a_run_ends_with_its_parent_turn_while_a_child_still_works() {
    let root = tempdir();
    let (worker_started_tx, worker_started) = mpsc::channel();
    let (release_worker_tx, release_worker) = mpsc::channel();
    let lead = Peer::serve(3, move |n, stream| {
        let reply = match n {
            0 => chat(Some(agent(
                "send",
                json!({"action":"send","name":"w","profile":"worker","prompt":"inspect"}),
            ))),
            1 => chat(None).replace("finished", RESTING),
            _ => chat(None).replace("finished", "read the completion"),
        };
        stream.write_all(&response(&reply)).unwrap();
    });
    let worker = Peer::serve(1, move |_, stream| {
        worker_started_tx.send(()).unwrap();
        release_worker.recv_timeout(HANG).unwrap();
        stream
            .write_all(&response(&chat(None).replace("finished", CHILD_WORDS)))
            .unwrap();
    });
    let mut lead_profile = profile("lead", &lead.url);
    lead_profile["agents"] = json!(["worker"]);
    lead_profile["policy"] = json!({"agent": "allow"});
    let mut worker_profile = lead_profile.clone();
    worker_profile["model"]["provider"]["endpoint"] = json!(worker.url);
    worker_profile["agents"] = json!([]);
    write(
        &root.path().join("config.json"),
        json!({
            "default": "fixture",
            "profiles": {"fixture": lead_profile, "worker": worker_profile},
        }),
    );
    let (mut owner, connection) = Owner::start(root.path());
    drop(connection);
    let mut command = crate::lh(root.path());
    command
        .args(["run", "--state-dir"])
        .arg(&owner.state)
        .args(["--session", "new", "--prompt", "delegate without waiting"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut run = Run(crate::forked(&mut command));
    worker_started.recv_timeout(HANG).unwrap();

    // The parent's turn ends and run prints its answer, while the worker
    // still waits for its provider.
    assert_eq!(lh_testkit::exited(&mut run.0), Some(0));
    let mut stdout = String::new();
    run.0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    assert_eq!(stdout, format!("{RESTING}\n"));

    let session = fs::read_dir(owner.state.join("sessions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let child = session.join("agents/w");
    let parent_records = records(&session);
    assert_eq!(
        parent_records
            .iter()
            .filter(
                |record| matches!(record, Record::Done(done) if done.outcome == Outcome::Completed)
            )
            .count(),
        1
    );
    assert!(
        !parent_records
            .iter()
            .any(|record| matches!(record, Record::Completion(_)))
    );
    assert!(
        !records(&child)
            .iter()
            .any(|record| matches!(record, Record::Done(_)))
    );
    assert_eq!(
        parent_records
            .iter()
            .filter_map(|record| match record {
                Record::Input(input) => Some(input),
                _ => None,
            })
            .count(),
        1,
        "only the run's own prompt entered the parent"
    );

    // The child finishing afterward still stores its full answer in the
    // parent's objects and wakes the idle parent, with no client attached.
    release_worker_tx.send(()).unwrap();
    assert!(lh_testkit::until(|| records(&child).iter().any(
        |record| matches!(record, Record::Done(done) if done.outcome == Outcome::Completed)
    )));
    assert!(lh_testkit::until(|| {
        let records = records(&session);
        records
            .iter()
            .filter(
                |record| matches!(record, Record::Done(done) if done.outcome == Outcome::Completed),
            )
            .count()
            >= 2
            && records
                .iter()
                .any(|record| matches!(record, Record::Completion(_)))
    }));
    let parent_records = records(&session);
    let completion = parent_records
        .iter()
        .find_map(|record| match record {
            Record::Completion(completion) => Some(completion),
            _ => None,
        })
        .unwrap();
    assert_eq!(completion.child, "w");
    assert_eq!(completion.header, "w (worker): done · 1 turn");
    assert_eq!(completion.bytes, CHILD_WORDS.len() as u64);
    assert_eq!(completion.preview, CHILD_WORDS);
    assert!(completion.load.starts_with("agent-w-"));
    let value = completion.value.as_ref().expect("the answer was stored");
    let objects = lh_host::objects::Objects::open(&session).unwrap();
    objects.verify(value).unwrap();
    let mut stored = String::new();
    objects
        .read(value)
        .unwrap()
        .read_to_string(&mut stored)
        .unwrap();
    assert_eq!(stored, CHILD_WORDS);
    assert!(
        !parent_records.iter().any(|record| matches!(
            record,
            Record::Message { message, .. }
                if message.content.as_deref() == Some(CHILD_WORDS)
        )),
        "the full child answer stays out of the parent context"
    );
    assert!(completion.valid());

    owner.stop(libc::SIGTERM);
    let requests = lead.finish();
    assert_eq!(requests.len(), 3);
    assert_eq!(worker.finish().len(), 1);
}
