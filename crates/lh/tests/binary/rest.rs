//! A real run rests for work its session delegated, not merely for its model.
use crate::daemon::{self, Owner};
use lh_core::{conversation::Role, record::InputOrigin};
use lh_daemon::log;
use lh_host::file::Directory;
use lh_session::{
    protocol::{Down, Event, Up},
    record::{Outcome, Record},
};
use lh_testkit::{HANG, Peer, body, chat, profile, response, tempdir, write};
use serde_json::json;
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    process::{Child, Stdio},
    sync::mpsc,
};

const NOTICE: &str = "Agents you started ended a turn you did not wait for";
const CHILD_WORDS: &str = "private child findings available only through wait";
const RESTING: &str = "I delegated the work";
const LAST: &str = "the lead's last answer";

struct Run(Child);

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn agent(id: &str, arguments: serde_json::Value) -> serde_json::Value {
    json!([{"index":0,"id":id,"type":"function","function":{
        "name":"agent","arguments":arguments.to_string()}}])
}

fn records(path: &Path) -> Vec<Record> {
    log::read(&Directory::open(path).unwrap()).unwrap()
}

#[test]
fn a_run_rests_until_its_child_ends_and_takes_one_owner_notice() {
    resting_run(false);
}

#[test]
fn a_user_stopped_child_sends_no_notice_to_the_resting_run() {
    resting_run(true);
}

fn resting_run(stopped: bool) {
    let root = tempdir();
    let (at_answer, answering) = mpsc::channel();
    let (answer, answer_now) = mpsc::channel();
    let (at_notice, noticing) = mpsc::channel();
    let (continue_lead, lead_now) = mpsc::channel();
    let lead = Peer::serve(4, move |n, stream| {
        let reply = match n {
            0 => chat(Some(agent(
                "send",
                json!({"name":"w","profile":"worker","prompt":"inspect"}),
            ))),
            1 => {
                at_answer.send(()).unwrap();
                answer_now.recv_timeout(HANG).unwrap();
                chat(None).replace("finished", RESTING)
            }
            2 => {
                at_notice.send(()).unwrap();
                if !stopped {
                    lead_now.recv_timeout(HANG).unwrap();
                }
                chat(Some(agent("wait", json!({"wait":["w"]}))))
            }
            _ => chat(None).replace("finished", LAST),
        };
        stream.write_all(&response(&reply)).unwrap();
    });
    let (child_started, child_working) = mpsc::channel();
    let (finish_child, child_now) = mpsc::channel();
    let worker = Peer::serve(1, move |_, stream| {
        child_started.send(()).unwrap();
        if stopped {
            stream.set_read_timeout(Some(HANG)).unwrap();
            assert_eq!(
                stream.read(&mut [0]).unwrap(),
                0,
                "stop cancels the child request"
            );
        } else {
            child_now.recv_timeout(HANG).unwrap();
            stream
                .write_all(&response(&chat(None).replace("finished", CHILD_WORDS)))
                .unwrap();
        }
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
    let (mut owner, mut connection) = Owner::start(root.path());
    let mut command = crate::lh(root.path());
    command
        .args(["run", "--state-dir"])
        .arg(&owner.state)
        .args(["--session", "new", "--prompt", "delegate without waiting"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut run = Run(crate::forked(&mut command));
    answering.recv_timeout(HANG).unwrap();
    child_working.recv_timeout(HANG).unwrap();
    let session = fs::read_dir(owner.state.join("sessions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let id = session.file_name().unwrap().to_str().unwrap();
    let child = session.join("agents/w");
    connection
        .send(&Up::Subscribe {
            session: id.into(),
            after: None,
        })
        .unwrap();
    assert!(matches!(
        daemon::next(&connection),
        Down::Event {
            event: Event::Head { .. },
            ..
        }
    ));
    answer.send(()).unwrap();

    // The lead's answer is durably visible while the gated child still works.
    let resting = (0..64).any(|_| {
        matches!(daemon::next(&connection),
            Down::Event { event: Event::Record { record, .. }, .. }
                if matches!(record.as_ref(), Record::Message { message, .. }
                    if message.role == Role::Assistant && message.content.as_deref() == Some(RESTING)))
    });
    assert!(resting, "the lead never recorded its answer");
    assert!(
        run.0.try_wait().unwrap().is_none(),
        "a model answer alone must not end run"
    );
    assert!(
        !records(&session)
            .iter()
            .any(|r| matches!(r, Record::Done(_)))
    );
    assert!(!records(&child).iter().any(|r| matches!(r, Record::Done(_))));

    if stopped {
        connection
            .send(&Up::Stop {
                session: format!("{id}/w"),
            })
            .unwrap();
    } else {
        finish_child.send(()).unwrap();
        noticing.recv_timeout(HANG).unwrap();
        assert!(
            records(&child)
                .iter()
                .any(|r| matches!(r, Record::Done(done) if done.outcome == Outcome::Completed))
        );
        assert!(
            !records(&session)
                .iter()
                .any(|r| matches!(r, Record::Done(_)))
        );
        assert!(run.0.try_wait().unwrap().is_none());
        continue_lead.send(()).unwrap();
    }
    assert_eq!(lh_testkit::exited(&mut run.0), Some(0));
    let mut stdout = String::new();
    run.0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    assert_eq!(
        stdout,
        format!("{}\n", if stopped { RESTING } else { LAST })
    );
    let lead_records = records(&session);
    let done: Vec<_> = lead_records
        .iter()
        .filter(|r| matches!(r, Record::Done(_)))
        .collect();
    assert_eq!(done.len(), 1);
    assert!(matches!(done[0], Record::Done(done) if done.outcome == Outcome::Completed));
    assert!(matches!(records(&child).last().unwrap(), Record::Done(done)
        if done.outcome == if stopped { Outcome::Cancelled } else { Outcome::Completed }));
    let inputs: Vec<_> = lead_records
        .iter()
        .filter_map(|r| match r {
            Record::Input(input) => Some(input),
            _ => None,
        })
        .collect();
    assert_eq!(
        inputs
            .iter()
            .filter(|input| input.origin == InputOrigin::Children)
            .count(),
        usize::from(!stopped)
    );
    assert_eq!(
        inputs
            .iter()
            .filter(|input| input.origin != InputOrigin::Children)
            .count(),
        1,
        "only the actual user asked for work"
    );
    drop(connection);
    owner.stop(libc::SIGTERM);

    let requests = lead.stop();
    assert_eq!(requests.len(), if stopped { 2 } else { 4 });
    if !stopped {
        let notice_request = body(&requests[2]);
        let messages = notice_request["messages"].as_array().unwrap();
        let notice = messages.last().unwrap();
        // The owner's notice has user role on the wire, but Children origin
        // in the log. It names the agent, never supplies the agent's words.
        assert_eq!(notice["role"], "user");
        assert!(notice["content"].as_str().unwrap().starts_with(NOTICE));
        assert!(!notice_request.to_string().contains(CHILD_WORDS));
        assert_eq!(
            messages
                .iter()
                .filter(|m| m["content"].as_str().is_some_and(|s| s.starts_with(NOTICE)))
                .count(),
            1
        );
        let waited = body(&requests[3]);
        let result = waited["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(result["role"], "tool");
        assert_eq!(result["tool_call_id"], "wait");
        assert!(result["content"].as_str().unwrap().contains(CHILD_WORDS));
    }
    assert_eq!(worker.finish().len(), 1);
}
