//! Real host leaves driven by deterministic actor inputs and loopback providers.
use super::common::now;
use lh_core::{
    argv::Argv,
    conversation::Role,
    error::Fact,
    policy::Action,
    record::{InputOrigin, Purpose},
    status::Phase,
};
use lh_daemon::{
    actor::{Actor, Mail, Workers},
    open,
    workers::Host,
};
use lh_host::{clock::Clock, config::Config, file::Directory};
use lh_session::{
    machine::{Delta, Input, Now, Request},
    protocol::Event,
    record::Record,
};
use lh_testkit::{
    Peer, TempDir, body, chat, events, merge_profile, profile, response, single, tempdir,
    tool_call, write,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    time::Duration,
};

/// How long `pump_while` waits between looks at the process, not at the clock.
const POLL: Duration = Duration::from_millis(5);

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
        Self::configured(endpoint, wire, json!({}))
    }

    fn configured(endpoint: &str, wire: &str, extra: Value) -> Self {
        let root = tempdir();
        let path = root.path().join("config.json");
        let mut p = profile("m", endpoint);
        p["model"]["provider"]["wire"] = json!(wire);
        p["model"]["max_tokens"] = json!(1024);
        merge_profile(&mut p, extra);
        write(&path, single(p));
        let mut config = Config::load(&path, None, None).unwrap();
        config.auto = true;
        let clock = Clock::test(None);
        let (opening, machine) = open::configured(&config, super::common::here(), "root", &clock);
        let dir = Directory::open(root.path()).unwrap();
        let workers = Host::new(config, root.path(), &opening[0], clock.clone());
        let (actor, mailbox) = Actor::create(&dir, &opening, machine, workers, now(0)).unwrap();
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
            effort: None,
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
            own: None,
            attended: false,
            grant: None,
            client: "00000000000000aa".into(),
            key: 1,
            text: "work".into(),
            files: Vec::new(),
            origin: InputOrigin::View,
        }));
    }

    /// Takes worker replies until `done` holds, letting the process it names act.
    /// A started shell answers no mail until it ends, so its own work is polled.
    fn pump_while(&mut self, done: impl Fn() -> bool) {
        let mut waited = Duration::ZERO;
        while !done() {
            assert!(waited < lh_testkit::HANG, "the process never acted");
            match self.mailbox.recv_timeout(POLL) {
                Ok(mail) => self.deliver(mail),
                Err(RecvTimeoutError::Timeout) => waited += POLL,
                Err(error) => panic!("worker did not answer: {error}"),
            }
        }
    }

    /// Drives worker replies and read requests until a durable Done is published.
    fn finish(&mut self) -> Vec<Record> {
        let (sender, events) = mpsc::sync_channel(256);
        self.deliver(Mail::Subscribe {
            after: None,
            view: sender.into(),
        });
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
            Delta::Call(Some("shell".into()))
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

/// Mid-stream silence under `IDLE_TIMEOUT_S` (e.g. a provider buffering a tool
/// call after streaming reasoning) succeeds; silence past it fails with status
/// 200 and preserves the reasoning already shown.
#[test]
fn mid_stream_silence_obeys_idle_timeout_and_preserves_reasoning() {
    let idle = u64::from(lh_config::settings::IDLE_TIMEOUT_S);
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
    for stall in [false, true] {
        let thought = events(&[json!({"choices":[{"index":0,"delta":{"reasoning":"plan"}}]})]);
        let call = chat(Some(json!([lh_testkit::call(0, "c", "printf ok")])));
        let (seen, waited) = mpsc::channel();
        let peer = Peer::serve(1, move |_, stream| {
            write!(stream, "{head}{thought}").unwrap();
            stream.flush().unwrap();
            waited.recv_timeout(lh_testkit::HANG).unwrap();
            if !stall {
                write!(stream, "{call}").unwrap();
                stream.flush().unwrap();
            } else {
                lh_testkit::until_closed(stream, || {});
            }
        });

        let mut session = Session::new(&peer.url);
        session.request(1);
        assert!(matches!(
            session.receive(),
            Mail::Input(Input::Delta {
                delta: Delta::Reasoning(text),
                ..
            }) if text == "plan"
        ));

        if !stall {
            session.clock.advance(Duration::from_secs(idle - 1));
            seen.send(()).unwrap();
            let exchange = loop {
                match session.receive() {
                    Mail::Input(Input::Delta {
                        delta: Delta::Call(_),
                        ..
                    }) => {}
                    Mail::Input(Input::Replied { exchange, .. }) => break exchange,
                    _ => panic!("unexpected worker input"),
                }
            };
            let reply = exchange.result.unwrap();
            assert_eq!(exchange.status, 200);
            assert_eq!(exchange.reasoning, "plan");
            assert_eq!(reply.message.tool_calls.len(), 1);
            assert_eq!(exchange.answer_ms.unwrap()[0], (idle - 1) * 1000);
        } else {
            let step = Duration::from_secs(idle + 1);
            let mut waited = Duration::ZERO;
            seen.send(()).unwrap();
            let exchange = loop {
                assert!(waited < lh_testkit::HANG, "request never timed out");
                session.clock.advance(step);
                match session.mailbox.recv_timeout(POLL) {
                    Ok(Mail::Input(Input::Replied { exchange, .. })) => break exchange,
                    Ok(_) => panic!("unexpected worker input"),
                    Err(RecvTimeoutError::Timeout) => waited += POLL,
                    Err(RecvTimeoutError::Disconnected) => panic!("worker channel closed"),
                }
            };
            assert_eq!(exchange.result.unwrap_err().name(), "RequestTimeout");
            assert_eq!(exchange.status, 200);
            assert_eq!(exchange.reasoning, "plan");
            assert!(exchange.answer_ms.is_none());
        }

        peer.finish();
    }
}

/// Whether a write found the client gone, rather than failed for a reason of
/// the test's own.
fn hung_up(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset};

    matches!(
        error.kind(),
        BrokenPipe | ConnectionAborted | ConnectionReset
    )
}

/// A reply held open by keepalives alone fails `STALL_S` after the provider's
/// last progress, or `IDLE_TIMEOUT_S` from the start before any; progress
/// keeps it alive past both. A step the worker does not answer is followed by
/// one it does, so the clock never runs ahead of what it has read.
#[test]
fn a_reply_held_open_without_progress_stalls() {
    let stall = u64::from(lh_config::settings::STALL_S);
    let idle = u64::from(lh_config::settings::IDLE_TIMEOUT_S);
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
    let keepalive = ": ping\n\n".to_owned();
    let thought =
        |text: &str| events(&[json!({"choices":[{"index":0,"delta":{"reasoning":text}}]})]);
    let end = chat(Some(json!([lh_testkit::call(0, "c", "printf ok")])));

    // Each step advances the clock by its seconds, then sends its bytes and
    // sees what the worker says, if it says anything.
    enum Then {
        Nothing,
        Thought(&'static str),
        Replied,
        Stalled(&'static str),
    }
    let scenarios = [
        // Keepalives alone, from the start.
        vec![
            (0, format!("{head}{keepalive}"), Then::Nothing),
            (idle - 1, keepalive.clone(), Then::Nothing),
            (1, keepalive.clone(), Then::Stalled("300s and no progress")),
        ],
        // Keepalives alone, after the provider made progress.
        vec![
            (0, format!("{head}{}", thought("a")), Then::Thought("a")),
            (stall - 1, keepalive.clone(), Then::Nothing),
            (1, keepalive.clone(), Then::Stalled("60s since")),
        ],
        // Single-line keepalive comments (without a blank line) still stall.
        vec![
            (0, format!("{head}{}", thought("a")), Then::Thought("a")),
            (stall - 1, ": ping\n".to_owned(), Then::Nothing),
            (1, ": ping\n".to_owned(), Then::Stalled("60s since")),
        ],
        // Reasoning, each within `STALL_S` of the last, past `IDLE_TIMEOUT_S`.
        std::iter::once((0, format!("{head}{}", thought("a")), Then::Thought("a")))
            .chain((0..idle / (stall - 1)).map(|_| {
                let more = format!("{keepalive}{}", thought("b"));
                (stall - 1, more, Then::Thought("b"))
            }))
            .chain([(stall - 1, format!("{keepalive}{end}"), Then::Replied)])
            .collect(),
    ];

    for steps in scenarios {
        let (send, sent) = mpsc::channel::<Option<String>>();
        let (connect, connected) = mpsc::channel();
        let peer = Peer::serve(1, move |_, stream| {
            connect.send(()).unwrap();
            while let Some(bytes) = sent.recv_timeout(lh_testkit::HANG).unwrap() {
                // The step that reaches a bound is one the worker may hang up
                // without reading: the deadline is past before its bytes
                // arrive, so the worker reads them or closes the socket, and
                // the peer that finds it closed has nothing left to say.
                let sent = stream
                    .write_all(bytes.as_bytes())
                    .and_then(|()| stream.flush());
                if let Err(error) = sent {
                    assert!(hung_up(&error), "{error}");

                    return;
                }
            }
        });
        let mut session = Session::new(&peer.url);
        session.request(1);
        // The request has begun, and its time with it, before the clock moves.
        connected.recv_timeout(lh_testkit::HANG).unwrap();

        for (seconds, bytes, then) in steps {
            session.clock.advance(Duration::from_secs(seconds));
            send.send(Some(bytes)).unwrap();
            // A reply ends when its connection does.
            if matches!(then, Then::Replied) {
                send.send(None).unwrap();
            }

            if matches!(then, Then::Nothing) {
                continue;
            }
            // What a reply's end streams first is not what this test is about.
            let mail = loop {
                match session.receive() {
                    Mail::Input(Input::Delta {
                        delta: Delta::Call(_),
                        ..
                    }) => {}
                    mail => break mail,
                }
            };
            match (then, mail) {
                (
                    Then::Thought(expected),
                    Mail::Input(Input::Delta {
                        delta: Delta::Reasoning(text),
                        ..
                    }),
                ) => assert_eq!(text, expected),
                (Then::Replied, Mail::Input(Input::Replied { exchange, .. })) => {
                    exchange.result.unwrap();
                }
                (Then::Stalled(waited), Mail::Input(Input::Replied { exchange, .. })) => {
                    let error = exchange.result.unwrap_err();
                    let said = error.facts().iter().find_map(|fact| match fact {
                        Fact::Detail("waited", said) => Some(said.clone()),
                        _ => None,
                    });

                    assert_eq!(error.name(), "Stalled");
                    assert!(
                        said.as_ref().is_some_and(|said| said.contains(waited)),
                        "{said:?}"
                    );
                    assert_eq!(exchange.status, 200);
                }
                (_, Mail::Input(Input::Replied { exchange, .. })) => {
                    panic!("replied {:?}", exchange.result.map(|_| ()))
                }
                _ => panic!("unexpected worker input"),
            }
        }

        let _ = send.send(None);
        peer.finish();
    }
}

/// A multi-read SSE event (> 8 KiB BufReader chunk, or preceded by a coalesced
/// keepalive) or a terminal `[DONE]` arriving after mid-stream silence past
/// `STALL_S` (but under `IDLE_TIMEOUT_S`) must finish being read and decoded
/// rather than failing mid-event as `Stalled`.
#[test]
fn multi_read_event_and_terminal_after_mid_stream_silence_do_not_stall() {
    let stall = u64::from(lh_config::settings::STALL_S);
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
    let thought = events(&[json!({"choices":[{"index":0,"delta":{"reasoning":"plan"}}]})]);
    let big_cmd = format!("printf {}", "x".repeat(16 * 1024));
    let big_call = chat(Some(json!([lh_testkit::call(0, "c", &big_cmd)])));
    let coalesced = format!(": ping\n\n{big_call}");

    // Case 1 & 2: > 8 KiB tool call (and keepalive + > 8 KiB tool call in one
    // read) arriving after `STALL_S + 14` seconds of silence.
    for tail in [big_call, coalesced] {
        let thought = thought.clone();
        let (seen, waited) = mpsc::channel();
        let peer = Peer::serve(1, move |_, stream| {
            write!(stream, "{head}{thought}").unwrap();
            stream.flush().unwrap();
            waited.recv_timeout(lh_testkit::HANG).unwrap();
            stream.write_all(tail.as_bytes()).unwrap();
            stream.flush().unwrap();
        });

        let mut session = Session::new(&peer.url);
        session.request(1);
        assert!(matches!(
            session.receive(),
            Mail::Input(Input::Delta {
                delta: Delta::Reasoning(text),
                ..
            }) if text == "plan"
        ));

        session.clock.advance(Duration::from_secs(stall + 14));
        seen.send(()).unwrap();

        let exchange = loop {
            match session.receive() {
                Mail::Input(Input::Delta {
                    delta: Delta::Call(_),
                    ..
                }) => {}
                Mail::Input(Input::Replied { exchange, .. }) => break exchange,
                _ => panic!("unexpected worker input"),
            }
        };

        let reply = exchange.result.unwrap();
        assert_eq!(exchange.status, 200);
        assert_eq!(exchange.reasoning, "plan");
        assert_eq!(reply.message.tool_calls.len(), 1);
        peer.finish();
    }

    // Case 3: `[DONE]` + EOF arriving after `STALL_S + 14` seconds of silence
    // following text must not stall in `Events::finish` while reading EOF.
    let text = events(&[json!({"choices":[{"index":0,"delta":{"content":"done"}}]})]);
    let finish = format!(
        "{}data: [DONE]\n\n",
        events(&[json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})])
    );
    let (seen, waited) = mpsc::channel();
    let peer = Peer::serve(1, move |_, stream| {
        write!(stream, "{head}{text}").unwrap();
        stream.flush().unwrap();
        waited.recv_timeout(lh_testkit::HANG).unwrap();
        stream.write_all(finish.as_bytes()).unwrap();
        stream.flush().unwrap();
    });

    let mut session = Session::new(&peer.url);
    session.request(1);
    assert!(matches!(
        session.receive(),
        Mail::Input(Input::Delta {
            delta: Delta::Text(text),
            ..
        }) if text == "done"
    ));

    session.clock.advance(Duration::from_secs(stall + 14));
    seen.send(()).unwrap();

    let Mail::Input(Input::Replied { exchange, .. }) = session.receive() else {
        panic!("unexpected worker input");
    };
    let reply = exchange.result.unwrap();
    assert_eq!(exchange.status, 200);
    assert_eq!(reply.message.content.as_deref(), Some("done"));
    peer.finish();
}

/// An unfinished SSE event that trickles bytes without terminating still fails
/// as `Stalled` once `STALL_S` elapses since its first bytes arrived.
#[test]
fn unfinished_event_still_stalls_at_stall_limit() {
    let stall = u64::from(lh_config::settings::STALL_S);
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
    let thought = events(&[json!({"choices":[{"index":0,"delta":{"reasoning":"a"}}]})]);
    let (send, sent) = mpsc::channel::<Option<String>>();
    let peer = Peer::serve(1, move |_, stream| {
        write!(stream, "{head}{thought}").unwrap();
        stream.flush().unwrap();
        while let Some(chunk) = sent.recv_timeout(lh_testkit::HANG).unwrap() {
            if stream.write_all(chunk.as_bytes()).is_err() || stream.flush().is_err() {
                break;
            }
        }
    });

    let mut session = Session::new(&peer.url);
    session.request(1);
    assert!(matches!(
        session.receive(),
        Mail::Input(Input::Delta {
            delta: Delta::Reasoning(text),
            ..
        }) if text == "a"
    ));

    // Begin an unfinished data line without a newline, then trickle bytes
    // across `STALL_S`. Regardless of when the worker reads the first chunk,
    // advancing in `stall / 2` steps crosses `STALL_S` within a few steps.
    send.send(Some("data: {\"choices\":".to_owned())).unwrap();
    let step = Duration::from_secs(stall / 2);
    let mut waited = Duration::ZERO;
    let exchange = loop {
        assert!(waited < lh_testkit::HANG, "unfinished event never stalled");
        session.clock.advance(step);
        let _ = send.send(Some("x".to_owned()));
        match session.mailbox.recv_timeout(POLL) {
            Ok(Mail::Input(Input::Replied { exchange, .. })) => break exchange,
            Ok(_) => panic!("unexpected worker input"),
            Err(RecvTimeoutError::Timeout) => waited += POLL,
            Err(RecvTimeoutError::Disconnected) => panic!("worker channel closed"),
        }
    };

    let error = exchange.result.unwrap_err();
    let said = error.facts().iter().find_map(|fact| match fact {
        Fact::Detail("waited", said) => Some(said.clone()),
        _ => None,
    });
    assert_eq!(error.name(), "Stalled");
    assert!(
        said.as_ref()
            .is_some_and(|said| said.contains("for an unfinished event")),
        "{said:?}"
    );
    assert_eq!(exchange.status, 200);
    assert_eq!(exchange.reasoning, "a");

    let _ = send.send(None);
    peer.finish();
}

/// Bounded protocol milestones carrying no visible text (Gemini `</thought>`,
/// Anthropic `signature_delta`/`content_block_stop`, Responses
/// `reasoning_summary_text.done`/`output_item.done`, Gemini Interactions
/// `thought_signature`/`step.stop`) arriving after mid-stream silence past
/// `STALL_S` (under `IDLE_TIMEOUT_S`) must count as progress so the next read
/// does not falsely stall.
#[test]
fn protocol_transitions_after_mid_stream_silence_do_not_stall() {
    let stall = u64::from(lh_config::settings::STALL_S);
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
    // Pad each milestone event to exact 8 KiB (`BufReader`'s default capacity)
    // so `BufReader` drains completely at the event's blank line and the very
    // next event deterministically calls `Response::read` with `framing(false)`.
    let pad_event = |prefix: &str, suffix: &str| {
        let used = prefix.len() + suffix.len();
        assert!(used < 8192);
        format!("{prefix}{}{suffix}", " ".repeat(8192 - used))
    };

    let cases: [(&str, Value, String, String); 4] = [
        (
            "chat_completions",
            json!({"model": {"provider": {"dialect": "gemini"}}}),
            events(&[json!({"choices":[{"index":0,"delta":{"content":"<thought>plan"}}]})]),
            format!(
                "{}{}",
                pad_event(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"</thought>\"}}]",
                    "}\n\n",
                ),
                chat(Some(json!([lh_testkit::call(0, "c", "printf ok")]))),
            ),
        ),
        (
            "anthropic_messages",
            json!({}),
            concat!(
                "event: message_start\n",
                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"stop_reason\":null}}\n\n",
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"plan\"}}\n\n",
            )
            .to_owned(),
            format!(
                "{}{}{}{}",
                pad_event(
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_1\"}",
                    "}\n\n",
                ),
                pad_event(
                    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0",
                    "}\n\n",
                ),
                pad_event(
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}",
                    "}\n\n",
                ),
                concat!(
                    "event: content_block_delta\n",
                    "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                    "event: content_block_stop\n",
                    "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
                    "event: message_delta\n",
                    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                    "event: message_stop\n",
                    "data: {\"type\":\"message_stop\"}\n\n",
                ),
            ),
        ),
        (
            "openai_responses",
            json!({}),
            concat!(
                "event: response.created\n",
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\n\n",
                "event: response.output_item.added\n",
                "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\"}}\n\n",
                "event: response.reasoning_summary_text.delta\n",
                "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"item_id\":\"rs_1\",\"delta\":\"plan\"}\n\n",
            )
            .to_owned(),
            format!(
                "{}{}{}{}",
                pad_event(
                    "event: response.reasoning_summary_text.done\ndata: {\"type\":\"response.reasoning_summary_text.done\",\"output_index\":0,\"item_id\":\"rs_1\"",
                    "}\n\n",
                ),
                pad_event(
                    "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"status\":\"completed\",\"summary\":[],\"encrypted_content\":null}",
                    "}\n\n",
                ),
                pad_event(
                    "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"id\":\"m_1\",\"type\":\"message\"}",
                    "}\n\n",
                ),
                concat!(
                    "event: response.output_text.delta\n",
                    "data: {\"type\":\"response.output_text.delta\",\"output_index\":1,\"item_id\":\"m_1\",\"delta\":\"ok\"}\n\n",
                    "event: response.output_item.done\n",
                    "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"id\":\"m_1\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}}\n\n",
                    "event: response.completed\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"output\":[{\"id\":\"rs_1\",\"type\":\"reasoning\",\"status\":\"completed\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"plan\"}],\"encrypted_content\":\"enc_1\"},{\"id\":\"m_1\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n",
                ),
            ),
        ),
        (
            "gemini_interactions",
            json!({}),
            concat!(
                "event: interaction.created\n",
                "data: {\"interaction\":{\"object\":\"interaction\",\"model\":\"m\"},\"event_type\":\"interaction.created\"}\n\n",
                "event: step.start\n",
                "data: {\"index\":0,\"step\":{\"type\":\"thought\"},\"event_type\":\"step.start\"}\n\n",
                "event: step.delta\n",
                "data: {\"index\":0,\"delta\":{\"content\":{\"text\":\"plan\",\"type\":\"text\"},\"type\":\"thought_summary\"},\"event_type\":\"step.delta\"}\n\n",
            )
            .to_owned(),
            format!(
                "{}{}{}{}",
                pad_event(
                    "event: step.delta\ndata: {\"index\":0,\"delta\":{\"signature\":\"sig_1\",\"type\":\"thought_signature\"},\"event_type\":\"step.delta\"",
                    "}\n\n",
                ),
                pad_event(
                    "event: step.stop\ndata: {\"index\":0,\"event_type\":\"step.stop\"",
                    "}\n\n",
                ),
                pad_event(
                    "event: step.start\ndata: {\"index\":1,\"step\":{\"type\":\"model_output\"},\"event_type\":\"step.start\"",
                    "}\n\n",
                ),
                concat!(
                    "event: step.delta\n",
                    "data: {\"index\":1,\"delta\":{\"text\":\"ok\",\"type\":\"text\"},\"event_type\":\"step.delta\"}\n\n",
                    "event: step.stop\n",
                    "data: {\"index\":1,\"event_type\":\"step.stop\"}\n\n",
                    "event: interaction.completed\n",
                    "data: {\"interaction\":{\"status\":\"completed\"},\"event_type\":\"interaction.completed\"}\n\n",
                    "event: done\n",
                    "data: [DONE]\n\n",
                ),
            ),
        ),
    ];

    for (wire, extra, opening, tail) in cases {
        let (seen, waited) = mpsc::channel();
        let peer = Peer::serve(1, move |_, stream| {
            write!(stream, "{head}{opening}").unwrap();
            stream.flush().unwrap();
            waited.recv_timeout(lh_testkit::HANG).unwrap();
            stream.write_all(tail.as_bytes()).unwrap();
            stream.flush().unwrap();
        });

        let mut session = Session::configured(&peer.url, wire, extra);
        session.request(1);
        assert!(matches!(
            session.receive(),
            Mail::Input(Input::Delta {
                delta: Delta::Reasoning(text),
                ..
            }) if text == "plan"
        ));

        session.clock.advance(Duration::from_secs(stall + 14));
        seen.send(()).unwrap();

        let exchange = loop {
            match session.receive() {
                Mail::Input(Input::Delta {
                    delta: Delta::Call(_) | Delta::Text(_),
                    ..
                }) => {}
                Mail::Input(Input::Replied { exchange, .. }) => break exchange,
                _ => panic!("unexpected worker input on {wire}"),
            }
        };

        exchange
            .result
            .unwrap_or_else(|error| panic!("{wire} stalled after protocol transition: {error}"));
        assert_eq!(exchange.status, 200, "{wire}");
        assert_eq!(exchange.reasoning, "plan", "{wire}");
        peer.finish();
    }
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
fn shell_store_load_and_objects_match_executor() {
    let calls = json!([
        tool_call(
            0,
            "a",
            "shell",
            json!({"command":"printf abc","store":"saved"})
        ),
        tool_call(1, "b", "shell", json!({"command":"cat","load":"saved"})),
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
    let objects = lh_host::objects::Objects::open(session.root.path()).unwrap();
    for message in &tools {
        let result = message.result.as_ref().unwrap();
        assert!(result.started_ms.is_some());
        let value = result.value.as_ref().unwrap();
        objects.verify(value).unwrap();
        assert_eq!(fs::read(objects.path(&value.id)).unwrap(), b"abc");
        assert_eq!(
            value.id.as_str(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
    assert!(!session.root.path().join("tool-0.bin").exists());
    assert!(!session.root.path().join("tool-1.bin").exists());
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
    let calls = json!([tool_call(
        0,
        "slow",
        "shell",
        json!({"command":command,"timeout":1})
    )]);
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

/// A direct worker call still cannot start a server the profile does not offer.
#[test]
fn missing_mcp_config_is_refused_without_starting() {
    use lh_core::conversation::McpArguments;
    use lh_session::machine::{McpCall, ToolRequest};
    use std::sync::Arc;

    let mut session = Session::new("http://127.0.0.1:1");
    let requests = [ToolRequest::Mcp(McpCall {
        tool_call_id: "m".into(),
        arguments: Arc::new(McpArguments {
            server: "server".into(),
            tool: None,
            arguments: None,
            from: None,
            schema: false,
            timeout: None,
            store: None,
        }),
    })];
    for request in requests {
        let id = request.call().to_owned();
        let back = session.actor.handle();
        let grant = session.actor.machine().state().grant().unwrap().clone();
        session.actor.workers().run(
            lh_session::machine::Job {
                grant,
                request,
                ordinal: 0,
                loads: Vec::new(),
            },
            back,
        );
        let Mail::Input(Input::Ran { call, ran }) = session.receive() else {
            panic!()
        };
        assert_eq!(call, id);
        assert!(ran.unwrap_err().contains("unknown server \"server\""));
        assert!(session.mailbox.try_recv().is_err());
    }
}

/// Mutable attachments and mounts are copied once, before they can change.
#[test]
fn outside_files_freeze_to_objects_or_fail_clearly() {
    use lh_core::value::VALUE_LIMIT;
    use lh_session::machine::Outside;

    let root = tempdir();
    fs::write(root.path().join("notes"), b"mounted").unwrap();
    let mut session = Session::configured(
        "http://127.0.0.1:1",
        "chat_completions",
        json!({"mounts": {"docs": root.path()}}),
    );
    let back = session.actor.handle();
    let grant = session.actor.machine().state().grant().unwrap().clone();
    session.actor.workers().freeze(
        "c".into(),
        vec![Outside::Mounted("docs/notes".into())],
        grant.clone(),
        back,
    );
    let Mail::Input(Input::Frozen { call, frozen }) = session.receive() else {
        panic!()
    };
    assert_eq!(call, "c");
    let frozen = frozen.unwrap();
    assert_eq!(frozen.len(), 1);
    fs::write(root.path().join("notes"), b"changed").unwrap();
    let objects = lh_host::objects::Objects::open(session.root.path()).unwrap();
    objects.verify(&frozen[0]).unwrap();
    assert_eq!(fs::read(objects.path(&frozen[0].id)).unwrap(), b"mounted");

    // `/log` freezes a snapshot of the session's own log.jsonl.
    let back = session.actor.handle();
    session
        .actor
        .workers()
        .freeze("log".into(), vec![Outside::Log], grant.clone(), back);
    let Mail::Input(Input::Frozen {
        call: log_call,
        frozen: log_frozen,
    }) = session.receive()
    else {
        panic!()
    };
    assert_eq!(log_call, "log");
    let log_frozen = log_frozen.unwrap();
    assert_eq!(log_frozen.len(), 1);
    objects.verify(&log_frozen[0]).unwrap();
    let expected_log = fs::read(session.root.path().join("log.jsonl")).unwrap();
    assert!(!expected_log.is_empty());
    assert_eq!(
        fs::read(objects.path(&log_frozen[0].id)).unwrap(),
        expected_log
    );

    // A link in a mount is followed while it stays there: the mount shows
    // what is in it, not what something in it points at.
    let elsewhere = tempdir();
    fs::write(elsewhere.path().join("key"), b"secret").unwrap();
    let link = |to: &std::path::Path, name: &str| {
        std::os::unix::fs::symlink(to, root.path().join(name)).unwrap();
    };
    link("notes".as_ref(), "same");
    link(&elsewhere.path().join("key"), "key");

    let back = session.actor.handle();
    let inside = vec![Outside::Mounted("docs/same".into())];
    session
        .actor
        .workers()
        .freeze("c".into(), inside, grant.clone(), back);
    let Mail::Input(Input::Frozen { frozen: Ok(_), .. }) = session.receive() else {
        panic!("a link inside the mount is read")
    };

    let large = fs::File::create(root.path().join("large")).unwrap();
    large.set_len(VALUE_LIMIT + 1).unwrap();
    for (source, expected) in [
        (Outside::Mounted("docs/missing".into()), "cannot read"),
        (Outside::Mounted("missing/path".into()), "no mount is named"),
        (Outside::Mounted("docs/key".into()), "PathEscapes"),
        (Outside::Mounted("docs/large".into()), "ValueLimit"),
    ] {
        let back = session.actor.handle();
        session
            .actor
            .workers()
            .freeze("bad".into(), vec![source], grant.clone(), back);
        let Mail::Input(Input::Frozen {
            frozen: Err(why), ..
        }) = session.receive()
        else {
            panic!()
        };
        assert!(why.contains(expected), "{why}");
        assert!(session.mailbox.try_recv().is_err());
    }
}

/// A target has no name resolver: even a later binding cannot replace its stdin.
#[test]
fn jobs_read_frozen_bytes_and_lost_objects_never_start_commands() {
    use lh_core::{
        tool::ShellCall,
        value::{Kind, Load, VALUE_LIMIT},
    };
    use lh_session::machine::{Job, ToolRequest};

    let mut session = Session::new("http://127.0.0.1:1");
    let objects = lh_host::objects::Objects::open(session.root.path()).unwrap();
    let frozen = objects.put(b"old", VALUE_LIMIT, Kind::Bytes).unwrap();
    let rebound = objects.put(b"new", VALUE_LIMIT, Kind::Bytes).unwrap();
    assert_ne!(frozen.id, rebound.id);
    let marker = session.root.path().join("executed");
    let command = format!("printf ran > '{}'; cat", marker.display());
    let job = Job {
        grant: session.actor.machine().state().grant().unwrap().clone(),
        request: ToolRequest::Shell(ShellCall {
            tool_call_id: "c".into(),
            name: "shell".into(),
            command: Some(command),
            shell: Argv::read("/bin/sh\n-c").unwrap(),
            cwd: None,
            input: lh_core::argv::InputMode::Arg,
            env: std::collections::BTreeMap::new(),
            timeout: 10,
            max_timeout: 86_400,
            view: false,
            load: Some("same-name".into()),
            store: None,
            output_bytes: 32768,
        }),
        ordinal: 0,
        loads: vec![Load {
            slot: "stdin".into(),
            name: "same-name".into(),
            value: frozen.clone(),
        }],
    };
    let back = session.actor.handle();
    session.actor.workers().run(job.clone(), back);
    let Mail::Input(Input::Ran {
        ran: Ok(message), ..
    }) = session.receive()
    else {
        panic!()
    };
    let value = message.result.as_ref().unwrap().value.as_ref().unwrap();
    assert_eq!(fs::read(objects.path(&value.id)).unwrap(), b"old");
    assert!(marker.exists());
    fs::remove_file(&marker).unwrap();

    // Both a same-sized corruption and a missing object are lost, never fallback input.
    fs::write(objects.path(&frozen.id), b"bad").unwrap();
    for missing in [false, true] {
        if missing {
            fs::remove_file(objects.path(&frozen.id)).unwrap();
        }
        let back = session.actor.handle();
        session.actor.workers().run(job.clone(), back);
        let Mail::Input(Input::Ran { ran: Err(why), .. }) = session.receive() else {
            panic!()
        };
        assert!(why.contains("ValueLost"), "{why}");
        assert!(!marker.exists());
    }
}

/// Policy programs receive a real absolute object path, not a model-written path.
#[test]
fn consultation_adds_an_existing_frozen_path() {
    use lh_core::value::{Kind, VALUE_LIMIT};

    let mut session = Session::new("http://127.0.0.1:1");
    let objects = lh_host::objects::Objects::open(session.root.path()).unwrap();
    let value = objects.put(b"frozen", VALUE_LIMIT, Kind::Bytes).unwrap();
    let captured = session.root.path().join("policy-input");
    let program = Argv::try_from(vec![
        "/bin/sh".into(),
        "-c".into(),
        format!("cat > '{}'; exit 0", captured.display()),
    ])
    .unwrap();
    let back = session.actor.handle();
    session.actor.workers().consult(
        "c".into(),
        program,
        json!({"loads": [{"slot": "stdin", "name": "notes", "value": value}]}),
        back,
    );
    let Mail::Input(Input::Ruled { ruling: Ok(_), .. }) = session.receive() else {
        panic!()
    };
    let input: Value = serde_json::from_slice(&fs::read(captured).unwrap()).unwrap();
    let path = std::path::Path::new(input["loads"][0]["path"].as_str().unwrap());
    assert!(path.is_absolute());
    assert_eq!(fs::read(path).unwrap(), b"frozen");
    assert_eq!(input["loads"][0]["value"], json!(value));
}

#[path = "workers/limits.rs"]
mod limits;

#[path = "workers/values.rs"]
mod values;

/// What a person sends along is read from any mount of the profile, whole
/// or not at all.
#[test]
fn a_prompt_ends_with_the_files_a_person_sends_along() {
    use lh_core::conversation::PROMPT_LIMIT;

    let root = tempdir();
    let at = |name: &str| root.path().join(name);
    for dir in ["docs", "own"] {
        fs::create_dir(at(dir)).unwrap();
    }
    fs::write(at("docs/notes"), "mounted\n").unwrap();
    fs::write(at("own/fix.md"), "Fix it.").unwrap();
    fs::write(at("own/bytes"), [0xff, 0xfe]).unwrap();
    fs::write(at("secret"), "elsewhere").unwrap();
    std::os::unix::fs::symlink(at("secret"), at("own/leak")).unwrap();
    let large = fs::File::create(at("own/large")).unwrap();
    large.set_len(PROMPT_LIMIT as u64).unwrap();

    // The model reads one of the two mounts; the person reads both.
    let mut session = Session::configured(
        "http://127.0.0.1:1",
        "chat_completions",
        json!({"mounts": {"docs": at("docs")}, "private_mounts": {"own": at("own")}}),
    );
    let mut loaded = |text: &str, load: &[&str]| {
        let mut prompt = text.to_owned();
        let mut files = Vec::new();
        let load: Vec<String> = load.iter().map(|name| (*name).to_owned()).collect();
        let done = session
            .actor
            .workers()
            .loaded(&mut prompt, &mut files, &load, &[]);

        (prompt, done.map_err(|error| error.report(false)))
    };

    let (prompt, done) = loaded("see @own/fix.md", &["own/fix.md", "docs/notes"]);
    assert_eq!(done, Ok(()));
    assert_eq!(prompt, "see @own/fix.md\n\nFix it.\n\nmounted\n");

    for (name, expected) in [
        ("own/missing", "cannot read"),
        ("other/fix.md", "no mount is named \"other\""),
        ("own/../secret", "is not MOUNT/PATH"),
        ("own/leak", "PathEscapes"),
        ("own/bytes", "is not text"),
        ("own/large", "makes the prompt over 256 KiB"),
    ] {
        // The files before the one refused are not added either.
        let (prompt, done) = loaded("as it was", &["docs/notes", name]);

        assert_eq!(prompt, "as it was");
        let why = done.unwrap_err();
        assert!(why.contains(expected), "{why}");
    }
}

/// Valid minimal 1x1 PNG bytes for media attachment tests.
fn tiny_png() -> Vec<u8> {
    let chunk = |kind: &[u8], data: &[u8]| -> Vec<u8> {
        let len = (data.len() as u32).to_be_bytes();
        [&len[..], kind, data, &[0; 4]].concat()
    };
    let ihdr = [
        &1u32.to_be_bytes()[..],
        &1u32.to_be_bytes(),
        &[8, 2, 0, 0, 0],
    ]
    .concat();
    [
        &b"\x89PNG\r\n\x1a\n"[..],
        &chunk(b"IHDR", &ihdr),
        &chunk(b"IDAT", b"\x78\x9c\xff\xd9"),
        &chunk(b"IEND", b""),
    ]
    .concat()
}

/// The digest `lh_core` names stored bytes by.
fn digest(bytes: &[u8]) -> String {
    lh_core::digest::hex(&lh_host::file::sha256(bytes))
}

/// What the session stores under `id`.
fn stored(root: &std::path::Path, id: &str) -> Vec<u8> {
    fs::read(root.join("objects").join(id)).unwrap()
}

fn attached(id: &str, name: &str) -> lh_session::protocol::Attached {
    lh_session::protocol::Attached {
        id: id.to_owned(),
        name: name.to_owned(),
    }
}

#[test]
fn an_upload_is_stored_by_its_digest_as_media_or_as_text() {
    use lh_session::protocol::UploadedKind;

    let png = tiny_png();
    let mut session = Session::configured(
        "http://127.0.0.1:1",
        "chat_completions",
        json!({"model": {"media": ["image/png"]}}),
    );
    let root = session.root.path().to_owned();

    // Media the profile takes: stored whole, and named by its own bytes.
    let media = session.actor.workers().upload("shot.png", &png).unwrap();
    assert_eq!(media.kind, UploadedKind::Media);
    assert_eq!(media.name, "shot.png");
    assert_eq!(
        (media.bytes, media.id.as_str()),
        (png.len(), digest(&png).as_str())
    );
    assert_eq!(stored(&root, &media.id), png);

    // Text: the object a prompt may follow, by the same rule.
    let notes = b"the notes\n";
    let text = session.actor.workers().upload("notes.txt", notes).unwrap();
    assert_eq!(text.kind, UploadedKind::Text);
    assert_eq!(
        (text.bytes, text.id.as_str()),
        (notes.len(), digest(notes).as_str())
    );
    assert_eq!(stored(&root, &text.id), notes);
}

#[test]
fn an_upload_no_prompt_could_carry_is_refused() {
    use lh_core::conversation::PROMPT_LIMIT;
    use lh_session::protocol::UPLOAD_LIMIT;

    let mut session = Session::configured(
        "http://127.0.0.1:1",
        "chat_completions",
        json!({"model": {"media": ["image/png"]}}),
    );
    let why = |session: &mut Session, name: &str, bytes: &[u8]| {
        session
            .actor
            .workers()
            .upload(name, bytes)
            .unwrap_err()
            .report(false)
    };

    // The name is what a prompt would show on one line.
    assert!(why(&mut session, "a/b.png", b"x").contains("is not a file name"));

    // A kind the profile does not take is refused with what it is.
    let gif =
        b"GIF89a\x01\x00\x01\x00\x00\x00\x00\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x00\x3b";
    assert!(why(&mut session, "loop.gif", gif).contains("is GIF; this model takes"));

    // Neither media nor text: nothing a prompt could hold.
    assert!(why(&mut session, "raw.bin", &[0xff, 0xfe]).contains("is not text"));

    // A profile that takes no media has only text to take.
    let mut text_only = Session::configured("http://127.0.0.1:1", "chat_completions", json!({}));
    assert!(
        text_only
            .actor
            .workers()
            .upload("shot.png", &tiny_png())
            .unwrap_err()
            .report(false)
            .contains("is not text")
    );

    // Text a prompt could not hold whole, and bytes past any upload.
    assert!(
        why(&mut session, "long.txt", &vec![b'a'; PROMPT_LIMIT + 1]).contains("is over 256 KiB")
    );
    let over = vec![b'a'; UPLOAD_LIMIT + 1];
    assert!(why(&mut session, "huge.txt", &over).contains("is over 8 MiB"));
}

#[test]
fn a_prompt_names_uploads_by_digest_and_their_bytes_are_read_again() {
    use lh_core::media::Kind;

    let mut session = Session::configured(
        "http://127.0.0.1:1",
        "chat_completions",
        json!({"model": {"media": ["image/png"]}}),
    );
    let png = tiny_png();
    let shot = session.actor.workers().upload("shot.png", &png).unwrap();
    let notes = session
        .actor
        .workers()
        .upload("notes.txt", b"the notes")
        .unwrap();

    // Media is taken from the bytes stored, never from what a client said
    // of them: the digest, the size and the pixels are all re-derived.
    let mut prompt = "look".to_owned();
    let mut files = Vec::new();
    let uploads = [
        attached(&shot.id, "shot.png"),
        attached(&notes.id, "notes.txt"),
    ];
    session
        .actor
        .workers()
        .loaded(&mut prompt, &mut files, &[], &uploads)
        .unwrap();

    assert_eq!(prompt, "look\n\nthe notes");
    assert_eq!(files.len(), 1);
    let media = &files[0];
    assert_eq!(media.kind, Kind::Png);
    assert_eq!(
        (media.sha256.as_str(), media.bytes),
        (shot.id.as_str(), png.len())
    );
    assert_eq!((media.width, media.height), (1, 1));
    assert_eq!(media.name.as_deref(), Some("shot.png"));

    // A digest no session stores, and one that is no digest at all.
    let prompt = "keep".to_owned();
    let files: Vec<lh_core::media::Media> = Vec::new();
    let missing = digest(b"never uploaded");
    let why = |session: &mut Session, upload: &[lh_session::protocol::Attached]| {
        session
            .actor
            .workers()
            .loaded(&mut prompt.clone(), &mut Vec::new(), &[], upload)
            .unwrap_err()
            .report(false)
    };
    assert!(why(&mut session, &[attached(&missing, "gone.png")]).contains("is not stored"));
    assert!(
        why(&mut session, &[attached(&"z".repeat(64), "odd.png")])
            .contains("is not an uploaded file")
    );
    assert!(files.is_empty() && prompt == "keep");
}

#[test]
fn non_utf8_media_files_attach_to_objects_with_basename_and_enforce_limits() {
    use lh_core::media::{FILE_LIMIT, FILES_LIMIT, Kind};
    use lh_host::objects::Objects;

    let root = tempdir();
    let at = |name: &str| root.path().join(name);
    fs::create_dir_all(at("docs/sub")).unwrap();
    fs::create_dir_all(at("own")).unwrap();
    let png = tiny_png();
    let pdf = b"%PDF-1.7\nbody\n%%EOF";
    fs::write(at("docs/notes"), "plain text").unwrap();
    fs::write(at("docs/sub/chart.png"), &png).unwrap();
    fs::write(at("docs/note.pdf"), pdf).unwrap();
    fs::write(at("own/secret.png"), &png).unwrap();
    fs::write(
        at("docs/unsupported.gif"),
        b"GIF89a\x01\x00\x01\x00\x00\x00\x00\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x00\x3b",
    )
    .unwrap();
    let huge = fs::File::create(at("docs/huge.png")).unwrap();
    fs::write(at("docs/huge.png"), &png).unwrap();
    huge.set_len(FILE_LIMIT as u64 + 1).unwrap();

    let mut session = Session::configured(
        "http://127.0.0.1:1",
        "chat_completions",
        json!({
            "mounts": {"docs": at("docs")},
            "private_mounts": {"own": at("own")},
            "model": {"media": ["image/png", "application/pdf"]},
        }),
    );

    // Media-only prompt from both public and private mounts leaves prompt text untouched
    // and stores bytes in `objects/{sha256}` with `name: Some(basename)`.
    let mut prompt = "see @docs/sub/chart.png and @own/secret.png and @docs/note.pdf".to_owned();
    let mut files = Vec::new();
    let load: Vec<String> = ["docs/sub/chart.png", "own/secret.png", "docs/note.pdf"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    session
        .actor
        .workers()
        .loaded(&mut prompt, &mut files, &load, &[])
        .unwrap();
    assert_eq!(
        prompt,
        "see @docs/sub/chart.png and @own/secret.png and @docs/note.pdf"
    );
    assert_eq!(files.len(), 3);
    assert_eq!(files[0].name.as_deref(), Some("chart.png"));
    assert_eq!(files[0].kind, Kind::Png);
    assert_eq!(files[1].name.as_deref(), Some("secret.png"));
    assert_eq!(files[1].kind, Kind::Png);
    assert_eq!(files[2].name.as_deref(), Some("note.pdf"));
    assert_eq!(files[2].kind, Kind::Pdf);
    let objects = Objects::open(session.root.path()).unwrap();
    assert_eq!(
        fs::read(objects.path(&files[0].id().unwrap())).unwrap(),
        png
    );
    assert_eq!(
        fs::read(objects.path(&files[2].id().unwrap())).unwrap(),
        pdf
    );
    let legacy: Vec<_> = fs::read_dir(session.root.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|path| path.to_string_lossy().contains("/media-"))
        .collect();
    assert!(legacy.is_empty(), "no legacy media- files");

    // Mix of text + media appends text and attaches media.
    let mut mixed_prompt = "check".to_owned();
    let mut mixed_files = Vec::new();
    session
        .actor
        .workers()
        .loaded(
            &mut mixed_prompt,
            &mut mixed_files,
            &["docs/notes".into(), "docs/sub/chart.png".into()],
            &[],
        )
        .unwrap();
    assert_eq!(mixed_prompt, "check\n\nplain text");
    assert_eq!(mixed_files.len(), 1);
    assert_eq!(mixed_files[0].name.as_deref(), Some("chart.png"));

    // Over FILES_LIMIT is refused atomically without mutating prompt or files.
    let mut prompt = "keep".to_owned();
    let mut files = Vec::new();
    let too_many: Vec<String> = (0..=FILES_LIMIT)
        .map(|_| "docs/sub/chart.png".to_owned())
        .collect();
    let err = session
        .actor
        .workers()
        .loaded(&mut prompt, &mut files, &too_many, &[])
        .unwrap_err()
        .report(false);
    assert!(err.contains("at most 16 files"), "{err}");
    assert_eq!(prompt, "keep");
    assert!(files.is_empty());

    // Over FILE_LIMIT is refused without reading 384 MiB.
    let mut prompt = "keep".to_owned();
    let mut files = Vec::new();
    let err = session
        .actor
        .workers()
        .loaded(&mut prompt, &mut files, &["docs/huge.png".into()], &[])
        .unwrap_err()
        .report(false);
    assert!(err.contains("over 384 MiB"), "{err}");

    // Unsupported media kind is refused cleanly.
    let mut prompt = "keep".to_owned();
    let mut files = Vec::new();
    let err = session
        .actor
        .workers()
        .loaded(
            &mut prompt,
            &mut files,
            &["docs/unsupported.gif".into()],
            &[],
        )
        .unwrap_err()
        .report(false);
    assert!(err.contains("is GIF; this model takes"), "{err}");
}

#[test]
fn along_refuses_disallowed_media() {
    let root = tempdir();
    let at = |name: &str| root.path().join(name);
    fs::create_dir_all(at("docs")).unwrap();
    let png = tiny_png();
    fs::write(at("docs/shot.png"), &png).unwrap();
    fs::write(at("docs/doc.pdf"), b"%PDF-1.7\nbody\n%%EOF").unwrap();

    // Empty `profile.media` refuses non-UTF-8 PNG as "is not text" and creates no objects/.
    let mut no_media = Session::configured(
        "http://127.0.0.1:1",
        "chat_completions",
        json!({"mounts": {"docs": at("docs")}}),
    );
    let mut prompt = "look".to_owned();
    let mut files = Vec::new();
    let err = no_media
        .actor
        .workers()
        .loaded(&mut prompt, &mut files, &["docs/shot.png".into()], &[])
        .unwrap_err()
        .report(false);
    assert!(err.contains("is not text"), "{err}");
    assert!(!no_media.root.path().join("objects").exists());

    // PNG-only profile refuses PDF, and attaches nothing before it.
    let mut png_only = Session::configured(
        "http://127.0.0.1:1",
        "chat_completions",
        json!({"mounts": {"docs": at("docs")}, "model": {"media": ["image/png"]}}),
    );
    let mut prompt = "look".to_owned();
    let mut files = Vec::new();
    let err = png_only
        .actor
        .workers()
        .loaded(
            &mut prompt,
            &mut files,
            &["docs/shot.png".into(), "docs/doc.pdf".into()],
            &[],
        )
        .unwrap_err()
        .report(false);
    assert!(err.contains("is PDF; this model takes PNG"), "{err}");
    assert_eq!(prompt, "look");
    assert!(files.is_empty());
}

#[test]
fn along_enforces_load_limit_before_opening_files() {
    use lh_session::protocol::LOAD_LIMIT;

    let root = tempdir();
    let at = |name: &str| root.path().join(name);
    fs::create_dir_all(at("docs")).unwrap();
    fs::write(at("docs/note.txt"), "x").unwrap();

    let mut session = Session::configured(
        "http://127.0.0.1:1",
        "chat_completions",
        json!({"mounts": {"docs": at("docs")}}),
    );

    // Exactly LOAD_LIMIT entries succeed.
    let at_limit: Vec<String> = (0..LOAD_LIMIT).map(|_| "docs/note.txt".into()).collect();
    let mut prompt = "go".to_owned();
    let mut files = Vec::new();
    session
        .actor
        .workers()
        .loaded(&mut prompt, &mut files, &at_limit, &[])
        .unwrap();
    assert!(files.is_empty());
    assert_eq!(prompt.matches("\n\nx").count(), LOAD_LIMIT);

    // LOAD_LIMIT + 1 entries are rejected with InvalidPrompt before Pass 1
    // validates mounts or opens any file (nonexistent mount would otherwise
    // yield UnknownMount).
    let over_limit: Vec<String> = (0..=LOAD_LIMIT)
        .map(|_| "missing/none.txt".into())
        .collect();
    let mut prompt = "go".to_owned();
    let mut files = Vec::new();
    let err = session
        .actor
        .workers()
        .loaded(&mut prompt, &mut files, &over_limit, &[])
        .unwrap_err();
    assert_eq!(err.name(), "InvalidPrompt");
    assert!(
        err.report(false)
            .contains(&format!("at most {LOAD_LIMIT} files can be loaded")),
        "{}",
        err.report(false)
    );
    assert_eq!(prompt, "go");
}

#[test]
fn uploads_and_prompts_sanitize_and_deduplicate_attachment_names() {
    use lh_core::conversation::store_named;
    use lh_session::protocol::Attached;

    let png = tiny_png();
    let mut session = Session::configured(
        "http://127.0.0.1:1",
        "chat_completions",
        json!({"model": {"media": ["image/png"]}}),
    );

    let mac = session
        .actor
        .workers()
        .upload("Screenshot 2026-04-12 at 10.30.15.png", &png)
        .unwrap();
    assert_eq!(mac.name, "Screenshot-2026-04-12-at-10.30.15.png");
    assert!(store_named(&mac.name));

    let unicode = session.actor.workers().upload("日本語.png", &png).unwrap();
    assert_eq!(unicode.name, "file.png");
    assert!(store_named(&unicode.name));

    // Attaching two files with the same basename in one prompt yields distinct loadable names.
    let mut prompt = String::new();
    let mut files = Vec::new();
    let attached = vec![
        Attached {
            id: mac.id.clone(),
            name: "clip.png".into(),
        },
        Attached {
            id: mac.id.clone(),
            name: "clip.png".into(),
        },
    ];
    session
        .actor
        .workers()
        .loaded(&mut prompt, &mut files, &[], &attached)
        .unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].name.as_deref(), Some("clip.png"));
    assert_eq!(files[1].name.as_deref(), Some("clip-2.png"));
}
