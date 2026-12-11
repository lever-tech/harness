use super::common::*;
use lh_core::{argv::Argv, error::Error, status::Phase, time::Moment};
use lh_daemon::actor::{Actor, Handle, Mail, Workers};
use lh_session::machine::{Exchange, Input, Job, Outside, Request, Sent};
use serde_json::Value;
use std::sync::Arc;

struct RecordingWorkers {
    requests: Vec<(u64, u32)>,
    online: bool,
}

impl Workers for RecordingWorkers {
    fn request(&mut self, id: u64, request: Request, _back: Handle) {
        self.requests.push((id, request.attempt));
    }
    fn abort(&mut self, _id: u64) {}
    fn consult(&mut self, _call: String, _program: Argv, _input: Value, _back: Handle) {}
    fn freeze(
        &mut self,
        _call: String,
        _sources: Vec<Outside>,
        _grant: Arc<lh_core::grant::Grant>,
        _back: Handle,
    ) {
    }
    fn run(&mut self, _call: Job, _back: Handle) {}
    fn kill(&mut self, _call: &str) {}
    fn rest(&mut self, _key: u64, _back: Handle) {}
    fn reachable(&mut self) -> bool {
        self.online
    }
}

#[test]
fn the_actor_answers_a_probe_from_its_workers() {
    let dir = Dir::new();
    let workers = RecordingWorkers {
        requests: Vec::new(),
        online: false,
    };
    let (mut actor, mailbox) =
        Actor::create(&dir.0, &opening(), config(), workers, now(0)).unwrap();
    let answer = |actor: &mut Actor<RecordingWorkers>, ms| {
        let mail = mailbox.try_recv().expect("a probe was answered");
        assert!(matches!(mail, Mail::Input(Input::Probed { .. })));
        assert!(actor.deliver(mail, now(ms)));
    };

    assert!(actor.deliver(prompt(1, "hi"), now(1_000)));
    let failed = Exchange {
        result: Err(Error::new("ConnectFailed")),
        usage: None,
        content: String::new(),
        reasoning: String::new(),
        reasoning_field: None,
        status: 0,
        retry_after_ms: None,
        bytes: 0,
        output_ms: None,
        answer_ms: None,
        request_id: None,
        cost_usd_estimate: None,
        cold_usd_estimate: None,
        sent: Sent {
            body_sha256: "0000000000000000".into(),
            prefix: None,
            unsent_thinking: 0,
        },
    };
    let replied = Input::Replied {
        request: 1,
        exchange: Box::new(failed),
    };
    assert!(actor.deliver(Mail::Input(replied), now(1_100)));
    answer(&mut actor, 1_100);
    let status = actor.machine().status(Moment::from_millis(1_100)).unwrap();
    assert_eq!(status.phase, Phase::Offline);

    actor.workers().online = true;
    assert!(actor.deliver(Mail::Input(Input::Tick), now(4_100)));
    answer(&mut actor, 4_100);
    assert_eq!(actor.workers().requests, vec![(1, 1), (2, 2)]);
}
