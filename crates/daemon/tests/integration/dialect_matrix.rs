//! Cross-layer `(Wire, Dialect) × Fault` contract matrix driving real loopback
//! HTTP exchanges through `lh-config`, `lh-wire`, `lh-host`, `lh-session`, and
//! `lh-daemon` on the injected test clock.
use super::common::now;
use lh_core::{
    conversation::Role,
    error::Error,
    model::{Dialect, Wire},
    record::InputOrigin,
    status::Phase,
};
use lh_daemon::{
    actor::{Actor, Mail},
    open,
    workers::Host,
};
use lh_host::{clock::Clock, config::Config, file::Directory};
use lh_session::{
    machine::{Input, Now},
    protocol::Event,
    record::{Outcome, Record},
};
use lh_testkit::{Peer, TempDir, merge_profile, profile, response, single, tempdir, write};
use serde_json::{Value, json};
use std::{
    sync::mpsc::{self, Receiver},
    time::Duration,
};

struct MatrixSession {
    actor: Actor<Host>,
    mailbox: Receiver<Mail>,
    clock: Clock,
    _root: TempDir,
}

impl MatrixSession {
    fn open(endpoint: &str, wire: Wire, dialect: Dialect) -> Self {
        let root = tempdir();
        let path = root.path().join("config.json");
        let mut p = profile("m", endpoint);
        p["model"]["provider"]["wire"] = json!(wire.as_str());
        p["model"]["provider"]["dialect"] = json!(dialect.as_str());
        p["model"]["provider"]["api_key_command"] = json!("printf test-secret-key");
        p["model"]["max_tokens"] = json!(1024);
        merge_profile(&mut p, json!({}));
        write(&path, single(p));
        let mut config = Config::load(&path, None, None).unwrap();
        config.auto = true;
        let clock = Clock::test(None);
        let (opening, machine) = open::configured(&config, super::common::here(), "root", &clock);
        let dir = Directory::open(root.path()).unwrap();
        let workers = Host::new(config, None, root.path(), &opening[0], clock.clone());
        let (actor, mailbox) = Actor::create(&dir, &opening, machine, workers, now(0)).unwrap();
        Self {
            actor,
            mailbox,
            clock,
            _root: root,
        }
    }

    fn deliver(&mut self, mail: Mail) {
        let now = Now {
            at: self.clock.moment(),
            wall: self.clock.wall(),
        };
        assert!(self.actor.deliver(mail, now));
    }

    fn run_turn(&mut self, key: u64, prompt: &str) -> Vec<Record> {
        let (sender, events) = mpsc::sync_channel(256);
        self.deliver(Mail::Subscribe {
            after: None,
            view: sender.into(),
        });
        self.deliver(Mail::Input(Input::Prompt {
            own: None,
            attended: false,
            grant: None,
            client: "00000000000000aa".into(),
            key,
            text: prompt.into(),
            files: Vec::new(),
            origin: InputOrigin::View,
        }));

        let mut records = Vec::new();
        loop {
            for event in events.try_iter() {
                if let Event::Record { record, .. } = event {
                    let done = matches!(*record, Record::Done(_));
                    records.push((*record).clone());
                    if done {
                        return records;
                    }
                }
            }
            if let Some(status) = self.actor.machine().status(self.clock.moment())
                && status.phase == Phase::Retrying
            {
                self.clock.advance(Duration::from_secs(60));
                self.deliver(Mail::Input(Input::Tick));
                continue;
            }
            let mail = self
                .mailbox
                .recv_timeout(lh_testkit::HANG)
                .expect("worker did not answer");
            self.deliver(mail);
        }
    }
}

fn ok_stream(wire: Wire, text: &str) -> String {
    match wire {
        Wire::ChatCompletions => format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":{"role":"assistant","content":text},"finish_reason":"stop"}]})
        ),
        Wire::OpenaiResponses => {
            let msg = json!({"id":"m1","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":text}]});
            format!(
                "event: response.created\ndata: {}\n\nevent: response.output_item.added\ndata: {}\n\nevent: response.output_text.delta\ndata: {}\n\nevent: response.output_item.done\ndata: {}\n\nevent: response.completed\ndata: {}\n\n",
                json!({"type":"response.created","response":{"id":"r1"}}),
                json!({"type":"response.output_item.added","output_index":0,"item":{"id":"m1","type":"message","role":"assistant","content":[]}}),
                json!({"type":"response.output_text.delta","output_index":0,"item_id":"m1","delta":text}),
                json!({"type":"response.output_item.done","output_index":0,"item":msg}),
                json!({"type":"response.completed","response":{"id":"r1","status":"completed","output":[msg]}}),
            )
        }
        Wire::AnthropicMessages => format!(
            "event: message_start\ndata: {}\n\nevent: content_block_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\nevent: content_block_stop\ndata: {}\n\nevent: message_delta\ndata: {}\n\nevent: message_stop\ndata: {}\n\n",
            json!({"type":"message_start","message":{"id":"msg1","type":"message","role":"assistant","content":[],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}),
            json!({"type":"message_stop"}),
        ),
        Wire::GeminiInteractions => format!(
            "event: interaction.created\ndata: {}\n\nevent: step.start\ndata: {}\n\nevent: step.delta\ndata: {}\n\nevent: step.stop\ndata: {}\n\nevent: interaction.completed\ndata: {}\n\nevent: done\ndata: [DONE]\n\n",
            json!({"event_type":"interaction.created","interaction":{"object":"interaction"}}),
            json!({"event_type":"step.start","index":0,"step":{"type":"model_output"}}),
            json!({"event_type":"step.delta","index":0,"delta":{"type":"text","text":text}}),
            json!({"event_type":"step.stop","index":0}),
            json!({"event_type":"interaction.completed","interaction":{"status":"completed"}}),
        ),
    }
}

/// One reply that calls the shell with `command`, on `wire`.
fn call_stream(wire: Wire, command: &str) -> String {
    match wire {
        Wire::GeminiInteractions => {
            let arguments = json!({ "command": command }).to_string();
            let events = [
                json!({"event_type":"interaction.created","interaction":{"object":"interaction"}}),
                json!({"event_type":"step.start","index":0,"step":{"type":"function_call","id":"c1","name":"shell","arguments":{}}}),
                json!({"event_type":"step.delta","index":0,"delta":{"type":"arguments_delta","arguments":arguments}}),
                json!({"event_type":"step.stop","index":0}),
                json!({"event_type":"interaction.completed","interaction":{"status":"requires_action"}}),
            ];
            let mut stream = String::new();
            for event in events {
                let name = event["event_type"].as_str().unwrap().to_owned();
                stream += &format!("event: {name}\ndata: {event}\n\n");
            }
            stream + "event: done\ndata: [DONE]\n\n"
        }
        _ => {
            let calls = json!([lh_testkit::call(0, "c1", command)]);
            lh_testkit::stream(wire.as_str(), Some(calls))
        }
    }
}

fn partial_truncated_stream(wire: Wire) -> String {
    match wire {
        Wire::ChatCompletions => format!(
            "data: {}\n\n",
            json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"half"}}]})
        ),
        Wire::OpenaiResponses => format!(
            "event: response.created\ndata: {}\n\nevent: response.output_item.added\ndata: {}\n\nevent: response.output_text.delta\ndata: {}\n\n",
            json!({"type":"response.created","response":{"id":"r1"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"m1","type":"message","role":"assistant","content":[]}}),
            json!({"type":"response.output_text.delta","output_index":0,"item_id":"m1","delta":"half"}),
        ),
        Wire::AnthropicMessages => format!(
            "event: message_start\ndata: {}\n\nevent: content_block_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\n",
            json!({"type":"message_start","message":{"id":"msg1","type":"message","role":"assistant","content":[],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"half"}}),
        ),
        Wire::GeminiInteractions => format!(
            "event: interaction.created\ndata: {}\n\nevent: step.start\ndata: {}\n\nevent: step.delta\ndata: {}\n\n",
            json!({"event_type":"interaction.created","interaction":{"object":"interaction"}}),
            json!({"event_type":"step.start","index":0,"step":{"type":"model_output"}}),
            json!({"event_type":"step.delta","index":0,"delta":{"type":"text","text":"half"}}),
        ),
    }
}

fn sse_rejected_stream(wire: Wire) -> String {
    match wire {
        Wire::ChatCompletions => format!(
            "data: {}\n\n",
            json!([{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"bad input"}}])
        ),
        Wire::OpenaiResponses => format!(
            "event: response.failed\ndata: {}\n\n",
            json!({"type":"response.failed","response":{"id":"r1","error":{"code":"invalid_request_error","message":"bad input"}}})
        ),
        Wire::AnthropicMessages => format!(
            "event: error\ndata: {}\n\n",
            json!({"type":"error","error":{"type":"invalid_request_error","message":"bad input"}})
        ),
        Wire::GeminiInteractions => format!(
            "event: error\ndata: {}\n\n",
            json!({"event_type":"error","error":{"code":"missing_thought_signature","message":"signature required"}})
        ),
    }
}

fn http_json(status: u16, reason: &str, headers: &str, body: Value) -> Vec<u8> {
    let payload = body.to_string();
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{headers}Connection: close\r\n\r\n{payload}",
        payload.len()
    )
    .into_bytes()
}

fn header_present(raw_request: &str, needle: &str) -> bool {
    let head = raw_request.split("\r\n\r\n").next().unwrap_or(raw_request);
    head.to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}

#[test]
fn every_valid_wire_and_dialect_sends_expected_auth_and_routing_headers() {
    let cases = [
        (
            Wire::ChatCompletions,
            Dialect::Standard,
            vec!["authorization: bearer test-secret-key"],
        ),
        (
            Wire::ChatCompletions,
            Dialect::Gemini,
            vec!["authorization: bearer test-secret-key"],
        ),
        (
            Wire::ChatCompletions,
            Dialect::OpenCode,
            vec![
                "authorization: bearer test-secret-key",
                "x-opencode-session:",
            ],
        ),
        (
            Wire::OpenaiResponses,
            Dialect::Standard,
            vec!["authorization: bearer test-secret-key"],
        ),
        (
            Wire::OpenaiResponses,
            Dialect::ChatGpt,
            vec!["authorization: bearer test-secret-key", "session-id:"],
        ),
        (
            Wire::AnthropicMessages,
            Dialect::Standard,
            vec![
                "x-api-key: test-secret-key",
                "anthropic-version: 2023-06-01",
            ],
        ),
        (
            Wire::GeminiInteractions,
            Dialect::Standard,
            vec!["x-goog-api-key: test-secret-key"],
        ),
    ];

    for (wire, dialect, expected_headers) in cases {
        let reply = if dialect == Dialect::ChatGpt {
            let body = ok_stream(wire, "hi");
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nX-Codex-Turn-State: aff-1\r\nConnection: close\r\n\r\n{body}"
            ).into_bytes()
        } else {
            response(&ok_stream(wire, "hi"))
        };
        let replies = if dialect == Dialect::ChatGpt {
            vec![reply, response(&ok_stream(wire, "second"))]
        } else {
            vec![reply]
        };
        let peer = Peer::start(replies);
        let mut session = MatrixSession::open(&peer.url, wire, dialect);
        let records = session.run_turn(1, "hello");
        assert!(
            records
                .iter()
                .any(|r| matches!(r, Record::Done(done) if done.outcome == Outcome::Completed)),
            "{wire:?}/{dialect:?}"
        );
        if dialect == Dialect::ChatGpt {
            let turn2 = session.run_turn(2, "again");
            assert!(
                turn2
                    .iter()
                    .any(|r| matches!(r, Record::Done(done) if done.outcome == Outcome::Completed))
            );
        }

        let requests = peer.finish();
        for header in expected_headers {
            assert!(
                header_present(&requests[0].head, header),
                "{wire:?}/{dialect:?} missing header {header:?} in:\n{}",
                requests[0].head
            );
        }
        if dialect == Dialect::ChatGpt {
            assert!(
                header_present(&requests[1].head, "x-codex-turn-state: aff-1"),
                "turn 2 missing affinity header:\n{}",
                requests[1].head
            );
        }
    }
}

#[test]
fn fault_matrix_classifies_retries_and_final_errors_uniformly_across_all_wires() {
    for wire in Wire::ALL {
        // 1. Mid-stream truncation after partial output keeps the partial
        // text, and the retry goes on from it with a note after it.
        let peer = Peer::start(vec![
            response(&partial_truncated_stream(wire)),
            response(&ok_stream(wire, "recovered")),
        ]);
        let mut session = MatrixSession::open(&peer.url, wire, Dialect::Standard);
        let records = session.run_turn(1, "go");
        let attempts: Vec<_> = records
            .iter()
            .filter_map(|r| match r {
                Record::Attempt(a) => Some(a),
                _ => None,
            })
            .collect();
        assert_eq!(attempts.len(), 2, "{wire:?} truncated retry");
        assert_ne!(
            attempts[0].body_sha256, attempts[1].body_sha256,
            "{wire:?} retry must carry the kept partial reply"
        );
        let kept = records.iter().any(|r| {
            matches!(r, Record::Message { message, .. }
                if message.role == Role::Assistant && message.content.as_deref() == Some("half"))
        });
        assert!(kept, "{wire:?} partial text must be kept in the log");
        assert!(
            records
                .iter()
                .any(|r| matches!(r, Record::Done(d) if d.outcome == Outcome::Completed)),
            "{wire:?} should complete after retry"
        );

        let requests = peer.finish();
        assert_eq!(requests.len(), 2);
        let first = String::from_utf8_lossy(&requests[0].body).into_owned();
        let retry = String::from_utf8_lossy(&requests[1].body).into_owned();
        assert!(
            !first.contains("stopped before it was complete"),
            "{wire:?}"
        );
        assert!(
            retry.contains("half"),
            "{wire:?} retry must send the partial text"
        );
        assert!(
            retry.contains("stopped before it was complete"),
            "{wire:?} retry must say to go on from it"
        );

        // 2. HTTP 429 transient rate limit with Retry-After retries and succeeds.
        let rate_limit = http_json(
            429,
            "Too Many Requests",
            "Retry-After: 1\r\n",
            json!({"error":{"type":"rate_limit_error","message":"slow down"}}),
        );
        let peer = Peer::start(vec![rate_limit, response(&ok_stream(wire, "after 429"))]);
        let mut session = MatrixSession::open(&peer.url, wire, Dialect::Standard);
        let records = session.run_turn(1, "go");
        assert!(
            records
                .iter()
                .any(|r| matches!(r, Record::Done(d) if d.outcome == Outcome::Completed)),
            "{wire:?} 429 retry"
        );
        assert_eq!(peer.finish().len(), 2);

        // 3. HTTP 402 numeric quota error fails immediately as QuotaExceeded (1 attempt).
        let quota = http_json(
            402,
            "Payment Required",
            "",
            json!({"error":{"code":402,"message":"Insufficient credits"}}),
        );
        let peer = Peer::start(vec![quota]);
        let mut session = MatrixSession::open(&peer.url, wire, Dialect::Standard);
        let records = session.run_turn(1, "go");
        let done = records
            .iter()
            .find_map(|r| match r {
                Record::Done(d) => Some(d),
                _ => None,
            })
            .expect("done record");
        assert_eq!(done.outcome, Outcome::Failed, "{wire:?} quota");
        assert_eq!(
            done.failure.as_ref().and_then(|e| e.error.as_deref()),
            Some(Error::QUOTA_EXCEEDED),
            "{wire:?} quota error"
        );
        assert_eq!(peer.finish().len(), 1, "{wire:?} quota must not retry");

        // 4. Streamed SSE 200 permanent error fails immediately as ProviderRejected (1 attempt).
        let peer = Peer::start(vec![response(&sse_rejected_stream(wire))]);
        let mut session = MatrixSession::open(&peer.url, wire, Dialect::Standard);
        let records = session.run_turn(1, "go");
        let done = records
            .iter()
            .find_map(|r| match r {
                Record::Done(d) => Some(d),
                _ => None,
            })
            .expect("done record");
        assert_eq!(done.outcome, Outcome::Failed, "{wire:?} sse rejected");
        assert_eq!(
            done.failure.as_ref().and_then(|e| e.error.as_deref()),
            Some(Error::PROVIDER_REJECTED),
            "{wire:?} sse rejected error"
        );
        assert_eq!(
            peer.finish().len(),
            1,
            "{wire:?} sse rejected must not retry"
        );
    }
}

/// A log is a replay case: folded to just before an attempt, it rebuilds the
/// very bytes that attempt sent, so a past decision point can be put to
/// another prompt or model with nothing recorded beyond the log. The bodies
/// are the ones the provider received, the log the one read back from disk.
#[test]
fn a_log_rebuilds_every_request_it_sent_byte_for_byte() {
    use lh_core::media::Urls;
    use lh_core::record::Purpose;
    use lh_session::fold::State;
    use lh_wire::request::{body, cache_key};

    for wire in Wire::ALL {
        let peer = Peer::start(vec![
            response(&call_stream(wire, "printf replayed")),
            response(&ok_stream(wire, "first")),
            response(&ok_stream(wire, "second")),
        ]);
        let mut session = MatrixSession::open(&peer.url, wire, Dialect::Standard);
        session.run_turn(1, "one");
        session.run_turn(2, "two");
        let sent = peer.finish();

        let dir = Directory::open(session._root.path()).unwrap();
        let records = lh_daemon::log::read(&dir).unwrap();
        let born = serde_json::to_vec(&records[0]).unwrap();
        let key = cache_key(lh_host::file::sha256, &born);

        let mut state = State::default();
        let mut rebuilt = Vec::new();
        for record in &records {
            if let Record::Attempt(attempt) = record
                && attempt.purpose == Purpose::Reply
            {
                let frame = state.frame().unwrap();
                let effort = state.settings().and_then(|settings| settings.effort);
                let mut messages = vec![frame.system()];
                let context = state.context().iter();
                messages.extend(context.map(|slot| (*slot.message).clone()));
                let mut urls = Urls::default();
                let encoded = body(
                    frame,
                    effort,
                    &messages,
                    &mut urls,
                    &key,
                    lh_host::file::sha256,
                )
                .unwrap();

                assert_eq!(
                    encoded.sha256, attempt.body_sha256,
                    "{wire:?}: the hash logged"
                );
                rebuilt.push(encoded.bytes);
            }
            state.apply(record).unwrap();
        }

        assert_eq!(
            rebuilt.len(),
            3,
            "{wire:?}: a call, its answer, a second turn"
        );
        for (n, (rebuilt, sent)) in rebuilt.iter().zip(&sent).enumerate() {
            assert!(
                rebuilt == &sent.body,
                "{wire:?}: request {n} rebuilt differs"
            );
        }
    }
}
