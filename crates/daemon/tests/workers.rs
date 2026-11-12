//! Real host leaves driven by deterministic actor inputs and loopback providers.
use lh_core::{argv::Argv, conversation::Role, policy::Action, record::InputOrigin, status::Phase};
use lh_daemon::{
    actor::{Actor, Mail, Workers},
    open,
    workers::Host,
};
use lh_host::{clock::Clock, config::Config, file::Directory};
use lh_session::{
    machine::{Delta, Input, Now, Purpose, Request},
    protocol::Event,
    record::Record,
};
use lh_testkit::{Peer, TempDir, body, chat, config, events, response, tempdir, write};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    sync::mpsc::{self, Receiver},
    time::Duration,
};

struct Session {
    actor: Actor<Host>,
    mailbox: Receiver<Mail>,
    clock: Clock,
    opening: Vec<Record>,
    root: TempDir,
}

impl Session {
    /// Builds the same opening and host as the headless entry, without a real clock.
    fn new(endpoint: &str) -> Self {
        Self::wire(endpoint, "chat_completions")
    }

    /// Selects one of the three unchanged wire decoders.
    fn wire(endpoint: &str, wire: &str) -> Self {
        let root = tempdir();
        let path = root.path().join("config.json");
        write(
            &path,
            config(json!({"endpoint":endpoint,"model":"m","wire":wire,"max_tokens":1024})),
        );
        let mut config = Config::load(&path, None).unwrap();
        config.auto = true;
        config.shell = Some(Argv::try_from(vec!["/bin/sh".into(), "-c".into()]).unwrap());
        let clock = Clock::test(None);
        let (opening, machine) = open::configured(&config, &clock).unwrap();
        let dir = Directory::open(root.path()).unwrap();
        let workers = Host::new(config, root.path(), clock.clone());
        let (actor, mailbox) = Actor::create(&dir, &opening, machine, workers).unwrap();
        Self {
            actor,
            mailbox,
            clock,
            opening,
            root,
        }
    }

    /// Posts a single provider request without involving the machine's retry logic.
    fn request(&mut self, id: u64) {
        let Record::Frame(frame) = &self.opening[1] else {
            panic!()
        };
        let request = Request {
            purpose: Purpose::Reply,
            frame: frame.clone(),
            messages: vec![],
            attempt: 1,
        };
        let back = self.actor.handle();
        self.actor.workers().request(id, request, back);
    }

    /// Takes one bounded worker message; no test clock is advanced by waiting.
    fn receive(&self) -> Mail {
        self.mailbox
            .recv_timeout(lh_testkit::HANG)
            .expect("worker did not answer")
    }

    /// Applies a mailbox input at the injected clock's current instant.
    fn deliver(&mut self, mail: Mail) {
        let now = Now {
            at: self.clock.moment(),
            wall: self.clock.wall(),
        };
        assert!(self.actor.deliver(mail, now));
    }

    /// Starts a machine turn, with no approver and all calls allowed.
    fn prompt(&mut self) {
        self.deliver(Mail::Input(Input::Prompt {
            client: "00000000000000aa".into(),
            key: 1,
            text: "work".into(),
            origin: InputOrigin::View,
        }));
    }

    /// Drives worker replies and read requests until a durable Done is published.
    fn finish(&mut self) -> Vec<Record> {
        let (sender, events) = mpsc::sync_channel(256);
        self.deliver(Mail::Subscribe(sender.into()));
        let mut records = vec![];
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
            let mail = self.receive();
            self.deliver(mail);
        }
    }
}

/// Visible deltas arrive before the terminal exchange; plain text is not a call.
#[test]
fn deltas_precede_reply_and_call_delta_means_arguments() {
    let stream = events(&[
        json!({"choices":[{"index":0,"delta":{"reasoning":"think"}}]}),
        json!({"choices":[{"index":0,"delta":{"content":"answer"}}]}),
    ]) + &chat(Some(json!([lh_testkit::call(0, "c", "printf x")])));
    let peer = Peer::start(vec![response(&stream)]);
    let mut session = Session::new(&peer.url);
    session.request(7);
    let mut deltas = vec![];
    let exchange = loop {
        match session.receive() {
            Mail::Input(Input::Delta { request: 7, delta }) => deltas.push(delta),
            Mail::Input(Input::Replied {
                request: 7,
                exchange,
            }) => break exchange,
            _ => panic!("unexpected worker input"),
        }
    };
    assert_eq!(
        deltas,
        vec![
            Delta::Reasoning("think".into()),
            Delta::Text("answer".into()),
            Delta::Call
        ]
    );
    assert!(exchange.result.is_ok());
    assert_eq!(exchange.content, "answer");
    assert_eq!(exchange.reasoning, "think");
    assert_eq!(exchange.status, 200);
    assert_eq!(exchange.bytes, stream.len());
    assert!(exchange.output_ms.is_some());
    assert!(exchange.answer_ms.is_some());
    assert!(session.mailbox.try_recv().is_err());
    assert_eq!(peer.finish().len(), 1);
}

/// Cancellation keeps the prefix already shown and sends one terminal input.
#[test]
fn abort_preserves_shown_prefix() {
    let (release, wait) = mpsc::channel();
    let peer = Peer::serve(1, move |_, stream| {
        let prefix = events(&[json!({"choices":[{"index":0,"delta":{"content":"prefix"}}]})]);
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{prefix}").unwrap();
        stream.flush().unwrap();
        wait.recv_timeout(lh_testkit::HANG).unwrap();
    });
    let mut session = Session::new(&peer.url);
    session.request(1);
    assert!(
        matches!(session.receive(), Mail::Input(Input::Delta { delta:Delta::Text(text), .. }) if text == "prefix")
    );
    session.actor.workers().abort(1);
    release.send(()).unwrap();
    let Mail::Input(Input::Replied { exchange, .. }) = session.receive() else {
        panic!()
    };
    assert_eq!(exchange.result.unwrap_err().name(), "Cancelled");
    assert_eq!(exchange.content, "prefix");
    assert!(exchange.bytes > 0);
    assert!(session.mailbox.try_recv().is_err());
    peer.finish();
}

/// A worker reports 503 evidence once; only a machine tick starts another request.
#[test]
fn service_unavailable_is_evidence_then_machine_retry() {
    let peer = Peer::start(vec![
        b"HTTP/1.1 503 Unavailable\r\nContent-Length: 2\r\nRetry-After: 2\r\nx-request-id: req-1\r\nConnection: close\r\n\r\n{}".to_vec(),
        response(&chat(None)),
    ]);
    let mut session = Session::new(&peer.url);
    session.prompt();
    let mail = session.receive();
    let Mail::Input(Input::Replied { exchange, .. }) = &mail else {
        panic!()
    };
    assert_eq!(exchange.status, 503);
    assert_eq!(exchange.retry_after_ms, Some(2000));
    assert_eq!(exchange.request_id.as_deref(), Some("req-1"));
    assert!(exchange.bytes > 0);
    assert!(exchange.result.is_err());
    session.deliver(mail);
    assert_eq!(
        session
            .actor
            .machine()
            .status(session.clock.moment())
            .unwrap()
            .phase,
        Phase::Retrying
    );
    assert!(session.mailbox.try_recv().is_err());
    session.clock.advance(Duration::from_secs(2));
    session.deliver(Mail::Input(Input::Tick));
    let records = session.finish();
    assert!(
        records
            .iter()
            .any(|record| matches!(record, Record::Done(_)))
    );
    assert_eq!(peer.finish().len(), 2);
}

/// Store, load and ordinary shell calls share the existing executor envelopes.
#[test]
fn shell_store_load_and_artifacts_match_executor() {
    let calls = json!([
        {"index":0,"id":"a","type":"function","function":{"name":"shell","arguments":json!({"command":"printf abc","store":"saved"}).to_string()}},
        {"index":1,"id":"b","type":"function","function":{"name":"shell","arguments":json!({"command":"cat","load":"saved"}).to_string()}}
    ]);
    let peer = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
    let mut session = Session::new(&peer.url);
    session.prompt();
    let records = session.finish();
    let tools: Vec<_> = records
        .iter()
        .filter_map(|record| match record {
            Record::Message { message, .. } if message.role == Role::Tool => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(tools.len(), 2);
    for (index, message) in tools.iter().enumerate() {
        let result = message.result.as_ref().unwrap();
        assert_eq!(
            result.artifact.as_deref(),
            Some(format!("tool-{index}.bin").as_str())
        );
        assert_eq!(
            fs::read(session.root.path().join(result.artifact.as_ref().unwrap())).unwrap(),
            b"abc"
        );
    }
    assert!(tools[1].content.as_deref().unwrap().contains("abc"));
    let requests = peer.finish();
    assert_eq!(
        body(&requests[1])["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "tool")
            .count(),
        2
    );
}

/// Kill reaches the host supervisor, including a sleeping process's descendants.
#[test]
fn kill_cancels_running_shell() {
    let root = tempdir();
    let marker = root.path().join("started");
    let command = format!("printf ready > '{}'; sleep 100", marker.display());
    let calls = json!([lh_testkit::call(0, "sleeping", &command)]);
    let peer = Peer::start(vec![response(&chat(Some(calls)))]);
    let mut session = Session::new(&peer.url);
    session.prompt();
    assert!(
        lh_testkit::until(|| {
            if let Ok(mail) = session.mailbox.try_recv() {
                session.deliver(mail);
            }
            marker.exists()
        }),
        "shell did not start"
    );
    session.actor.workers().kill("sleeping");
    let records = session.finish();
    assert!(records.iter().any(|record| matches!(record, Record::Message { message, .. }
        if message.role == Role::Tool && message.result.as_ref().is_some_and(|result| result.status == lh_core::conversation::Status::Cancelled))));
    peer.finish();
}

/// Consultation uses the policy leaf's exit and stderr contract, exactly once.
#[test]
fn policy_program_returns_ruling() {
    let mut session = Session::new("http://127.0.0.1:1");
    let back = session.actor.handle();
    let program = Argv::try_from(vec![
        "/bin/sh".into(),
        "-c".into(),
        "cat >/dev/null; printf denied >&2; exit 2".into(),
    ])
    .unwrap();
    session
        .actor
        .workers()
        .consult("c".into(), program, Value::Null, back);
    let Mail::Input(Input::Ruled { call, ruling }) = session.receive() else {
        panic!()
    };
    assert_eq!(call, "c");
    let ruling = ruling.unwrap();
    assert_eq!(ruling.action, Action::Deny);
    assert_eq!(ruling.why.as_deref(), Some("denied"));
    assert!(session.mailbox.try_recv().is_err());
}

/// Each provider wire streams text without falsely announcing a tool call.
#[test]
fn every_wire_streams_a_plain_answer() {
    for wire in ["chat_completions", "openai_responses", "anthropic_messages"] {
        let stream = lh_testkit::stream(wire, None);
        let peer = Peer::start(vec![response(&stream)]);
        let mut session = Session::wire(&peer.url, wire);
        session.request(1);
        let mut text = String::new();
        loop {
            match session.receive() {
                Mail::Input(Input::Delta {
                    delta: Delta::Text(more),
                    ..
                }) => text.push_str(&more),
                Mail::Input(Input::Delta {
                    delta: Delta::Reasoning(_),
                    ..
                }) => {}
                Mail::Input(Input::Replied { exchange, .. }) => {
                    assert!(exchange.result.is_ok(), "{wire}");
                    assert_eq!(exchange.content, text);
                    assert_eq!(exchange.bytes, stream.len());
                    break;
                }
                _ => panic!("unexpected input on {wire}"),
            }
        }
        assert_eq!(text, "finished");
        peer.finish();
    }
}

/// A second exchange is refused before it opens another thread or descriptor.
#[test]
fn request_slot_refuses_overlap() {
    let (release, wait) = mpsc::channel();
    let peer = Peer::serve(1, move |_, stream| {
        wait.recv_timeout(lh_testkit::HANG).unwrap();
        let _ = stream.write_all(&response(&chat(None)));
    });
    let mut session = Session::new(&peer.url);
    session.request(1);
    session.request(2);
    let Mail::Input(Input::Replied {
        request: 2,
        exchange,
    }) = session.receive()
    else {
        panic!()
    };
    assert_eq!(exchange.result.unwrap_err().name(), "WorkerLimit");
    assert_eq!(exchange.status, 0);
    assert_eq!(exchange.bytes, 0);
    release.send(()).unwrap();
    loop {
        if matches!(
            session.receive(),
            Mail::Input(Input::Replied { request: 1, .. })
        ) {
            break;
        }
    }
    assert_eq!(peer.finish().len(), 1);
}

/// The ordered effect slot rejects overlap; advancing the test clock times out the shell.
#[test]
fn shell_timeout_and_effect_slot_bound() {
    let root = tempdir();
    let marker = root.path().join("started");
    let command = format!("printf ready > '{}'; sleep 100", marker.display());
    let calls = json!([{"index":0,"id":"slow","type":"function","function":{
        "name":"shell", "arguments":json!({"command":command,"timeout":1}).to_string()
    }}]);
    let peer = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
    let mut session = Session::new(&peer.url);
    session.prompt();
    assert!(
        lh_testkit::until(|| {
            if let Ok(mail) = session.mailbox.try_recv() {
                session.deliver(mail);
            }
            marker.exists()
        }),
        "shell did not start"
    );
    let back = session.actor.handle();
    session.actor.workers().consult(
        "overlap".into(),
        Argv::read("/bin/true").unwrap(),
        Value::Null,
        back,
    );
    let Mail::Input(Input::Ruled { call, ruling }) = session.receive() else {
        panic!()
    };
    assert_eq!(call, "overlap");
    assert_eq!(ruling.err().unwrap().name(), "WorkerLimit");
    session.clock.advance(Duration::from_secs(2));
    let records = session.finish();
    assert!(records.iter().any(|record| matches!(record, Record::Message { message, .. }
        if message.role == Role::Tool && message.result.as_ref().is_some_and(|result| result.status == lh_core::conversation::Status::Timeout))));
    peer.finish();
}

/// Sibling tool variants receive one explicit refusal instead of disappearing.
#[test]
fn unimplemented_tools_answer_unsupported() {
    use lh_core::conversation::{AgentAction, AgentArguments, McpArguments};
    use lh_session::machine::{AgentCall, McpCall, ToolRequest};
    use std::sync::Arc;

    let mut session = Session::new("http://127.0.0.1:1");
    let requests = [
        ToolRequest::Mcp(McpCall {
            tool_call_id: "m".into(),
            arguments: Arc::new(McpArguments {
                server: "server".into(),
                tool: None,
                arguments: None,
                load: None,
                timeout: None,
                store: None,
            }),
        }),
        ToolRequest::Agent(AgentCall {
            tool_call_id: "a".into(),
            arguments: AgentArguments {
                action: AgentAction::Stop {
                    name: "child".into(),
                },
                store: None,
            },
            dispatch: None,
        }),
    ];
    for request in requests {
        let id = request.call().to_owned();
        let back = session.actor.handle();
        session.actor.workers().run(request, back);
        let Mail::Input(Input::Ran { call, ran }) = session.receive() else {
            panic!()
        };
        assert_eq!(call, id);
        assert_eq!(ran.unwrap_err(), "Unsupported");
        assert!(session.mailbox.try_recv().is_err());
    }
}
