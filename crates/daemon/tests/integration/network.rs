use super::common::*;
use lh_core::{
    argv::Argv,
    error::{Error, Result},
    status::Phase,
    time::Moment,
};
use lh_daemon::{
    actor::{Actor, Handle, Mail, Workers},
    registry::{Host, Post, Registry, Start},
};
use lh_host::{
    cancel::Flag,
    clock::Clock,
    http::Request as HttpRequest,
    mcp::Servers,
    network::{NetworkEvent, NetworkState, Watcher},
};
use lh_session::{
    machine::{Config, Exchange, Input, Job, Outside, Request, Sent},
    retry::Budget,
};
use serde_json::Value;
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{Receiver, channel},
    },
    thread,
};

struct RecordingWorkers {
    requests: Vec<(u64, u32)>,
    pool_clears: Arc<AtomicUsize>,
}

impl RecordingWorkers {
    fn new(pool_clears: Arc<AtomicUsize>) -> Self {
        Self {
            requests: Vec::new(),
            pool_clears,
        }
    }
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
    fn clear_http_pool(&mut self) {
        self.pool_clears.fetch_add(1, Ordering::SeqCst);
    }
}

fn failed_connect() -> Exchange {
    Exchange {
        result: Err(Error::new("ConnectFailed")),
        usage: None,
        content: String::new(),
        reasoning: String::new(),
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
    }
}

#[test]
fn actor_clears_http_pool_and_handles_offline_pause_on_network_events() {
    let dir = Dir::new();
    let pool_clears = Arc::new(AtomicUsize::new(0));
    let config = Config {
        retry: Budget {
            elapsed_ms: 5_000,
            base_ms: 1_000,
            ceiling_ms: 4_000,
            offline_ms: 30_000,
            seed: 0,
        },
        ..config()
    };

    let (mut actor, _mailbox) = Actor::create(
        &dir.0,
        &opening(),
        config,
        RecordingWorkers::new(pool_clears.clone()),
    )
    .unwrap();

    assert!(actor.deliver(prompt(1, "hi"), now(1_000)));
    assert_eq!(actor.workers().requests, vec![(1, 1)]);

    // Network failure puts the session into Retrying backoff.
    assert!(actor.deliver(
        Mail::Input(Input::Replied {
            request: 1,
            exchange: Box::new(failed_connect()),
        }),
        now(1_100),
    ));
    assert_eq!(
        actor
            .machine()
            .status(Moment::from_millis(1_100))
            .unwrap()
            .phase,
        Phase::Retrying
    );

    // Offline event clears HTTP pool and pauses backoff in Phase::Offline.
    assert!(actor.deliver(Mail::Input(Input::Network { online: false }), now(1_200)));
    assert_eq!(pool_clears.load(Ordering::SeqCst), 1);
    assert_eq!(
        actor
            .machine()
            .status(Moment::from_millis(1_200))
            .unwrap()
            .phase,
        Phase::Offline
    );

    // Online event clears HTTP pool again and wakes retry immediately (seed == 0).
    assert!(actor.deliver(Mail::Input(Input::Network { online: true }), now(10_000)));
    assert_eq!(pool_clears.load(Ordering::SeqCst), 2);
    assert_eq!(actor.workers().requests, vec![(1, 1), (2, 2)]);
}

struct MockHost {
    mailboxes: Vec<(String, Receiver<Mail>)>,
}

impl Host for MockHost {
    fn start(&mut self, start: Start<'_>) -> Result<Handle> {
        let (handle, mailbox) = lh_daemon::actor::mailbox();
        self.mailboxes.push((start.id.to_owned(), mailbox));
        Ok(handle)
    }
}

#[test]
fn registry_broadcasts_network_events_to_live_and_newly_woken_sessions() {
    let root = Dir::new();

    let (mut registry, _mailbox) = Registry::new(
        root.0.path().to_owned(),
        MockHost {
            mailboxes: Vec::new(),
        },
        8,
    );
    let inbox = registry.inbox();

    // Create first session while online.
    let (reply_tx, reply_rx) = channel();
    registry.deliver(
        Post::Create {
            id: None,
            profile: "default".into(),
            tree: None,
            directory: None,
            shells: Vec::new(),
            reply: reply_tx.into(),
        },
        Moment::from_millis(100),
    );
    let _alpha = reply_rx.recv().unwrap().unwrap();
    assert_eq!(registry.host().mailboxes.len(), 1);

    // Drive via injectable MockNetwork.
    let net_inbox = inbox.clone();
    let (_watcher, mock) = Watcher::mock(NetworkState::Online, move |event| {
        let _ = net_inbox.send(Post::Network(event));
    });

    mock.emit(NetworkEvent::Offline);
    registry.deliver(
        Post::Network(NetworkEvent::Offline),
        Moment::from_millis(200),
    );

    // First session received Input::Network { online: false }.
    let alpha_rx = &registry.host().mailboxes[0].1;
    let mut saw_offline = false;
    while let Ok(mail) = alpha_rx.try_recv() {
        if matches!(mail, Mail::Input(Input::Network { online: false })) {
            saw_offline = true;
        }
    }
    assert!(saw_offline, "live actor should receive offline broadcast");

    // Creating second session while registry is offline immediately notifies it of offline state.
    let (reply_tx, reply_rx) = channel();
    registry.deliver(
        Post::Create {
            id: None,
            profile: "default".into(),
            tree: None,
            directory: None,
            shells: Vec::new(),
            reply: reply_tx.into(),
        },
        Moment::from_millis(300),
    );
    let _beta = reply_rx.recv().unwrap().unwrap();
    let beta_rx = &registry.host().mailboxes[1].1;
    let mut beta_saw_offline = false;
    while let Ok(mail) = beta_rx.try_recv() {
        if matches!(mail, Mail::Input(Input::Network { online: false })) {
            beta_saw_offline = true;
        }
    }
    assert!(
        beta_saw_offline,
        "newly woken actor should learn registry is offline"
    );

    // Route change while online broadcasts online: true to both live actors.
    mock.emit(NetworkEvent::Changed);
    registry.deliver(
        Post::Network(NetworkEvent::Changed),
        Moment::from_millis(400),
    );

    for (name, rx) in &registry.host().mailboxes {
        let mut saw_online = false;
        while let Ok(mail) = rx.try_recv() {
            if matches!(mail, Mail::Input(Input::Network { online: true })) {
                saw_online = true;
            }
        }
        assert!(saw_online, "{name} should receive online/changed broadcast");
    }
}

#[test]
fn servers_clear_pool_closes_idle_keep_alive_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (closed_tx, closed_rx) = channel();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut req = [0u8; 1024];
        let _ = stream.read(&mut req);
        let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok";
        stream.write_all(reply).unwrap();

        // Wait for the client to drop the pooled keep-alive socket.
        let mut eof = [0u8; 8];
        let n = stream.read(&mut eof).unwrap_or(0);
        let _ = closed_tx.send(n == 0);
    });

    let servers = Servers::new(Clock::default());
    let client = servers.client().unwrap();
    let url = format!("http://{addr}/ping");
    let flag = Flag::new(false);
    let mut response = client.post(&url, HttpRequest::default(), &flag).unwrap();
    let mut body = String::new();
    response.read_to_string(&mut body).unwrap();
    assert_eq!(body, "ok");
    drop(response);

    // Route change flushes the pooled keep-alive socket immediately.
    servers.clear_pool();

    assert_eq!(closed_rx.recv_timeout(lh_testkit::HANG), Ok(true));
    server.join().unwrap();
}
