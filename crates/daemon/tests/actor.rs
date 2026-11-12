//! One session's actor over a real file, with workers that only take notes.
use lh_core::{
    argv::Argv,
    conversation::{Call, Message, Role},
    record::InputOrigin,
    time::{Moment, Wall},
    usage::Speed,
    wire::ModelResult,
};
use lh_daemon::{
    actor::{Actor, Handle, Mail, Workers},
    log::{self, Log},
};
use lh_host::file::Directory;
use lh_session::{
    machine::{Config, Delta, Exchange, Input, Now, Request, Sent, ToolRequest},
    protocol::{Event, Mirror, Want},
    record::{Record, VERSION},
    retry::Budget,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
        mpsc::{Receiver, channel, sync_channel},
    },
    thread,
};

const CLIENT: &str = "00000000000000aa";

/// A directory of the test's own, gone with it.
struct Dir(Directory);

impl Dir {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);

        let name = format!(
            "lh-daemon-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);

        Self(Directory::create(&path).unwrap())
    }

    fn log(&self) -> PathBuf {
        self.0.path().join(log::NAME)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0.path());
    }
}

fn opening() -> Vec<Record> {
    let records = json!([
        {"type": "session", "version": VERSION, "shell": ["sh", "-c"], "created_ms": 1},
        {"type": "frame", "endpoint": "https://example.test/v1", "wire": "chat_completions",
         "model": "m", "effort": null, "max_tokens": null, "instructions": "be brief",
         "tools": [{"name": "shell", "parameters": {"properties": {}}}],
         "extra_body": null, "cache_ttl": null},
    ]);

    serde_json::from_value(records).unwrap()
}

fn config() -> Config {
    Config {
        profile: "default".into(),
        auto: true,
        approver: true,
        policy: serde_json::from_value(json!({})).unwrap(),
        command_timeout_s: 60,
        retry: Budget::default(),
        ..Config::default()
    }
}

fn now(ms: u64) -> Now {
    Now {
        at: Moment::from_millis(ms),
        wall: Wall::from_millis(1_700_000_000_000 + ms),
    }
}

fn said(message: Message) -> Exchange {
    let reply = ModelResult {
        message,
        usage: None,
        speed: Speed::default(),
        replaced: Vec::new(),
    };

    Exchange {
        result: Ok(reply),
        usage: None,
        content: String::new(),
        reasoning: String::new(),
        status: 200,
        retry_after_ms: None,
        bytes: 0,
        output_ms: None,
        answer_ms: None,
        request_id: None,
        cost_usd_estimate: None,
        sent: Sent {
            body_sha256: "0123456789abcdef".into(),
            prefix: None,
            unsent_thinking: 0,
        },
    }
}

fn answer(text: &str) -> Exchange {
    said(Message::text(Role::Assistant, text.into()))
}

fn calls(commands: &[(&str, &str)]) -> Exchange {
    let tool_calls = (commands.iter())
        .map(|(id, command)| {
            let arguments = json!({ "command": command }).to_string();
            Call::shell((*id).into(), arguments)
        })
        .collect();

    said(Message {
        content: None,
        tool_calls,
        ..Message::text(Role::Assistant, String::new())
    })
}

fn prompt(key: u64, text: &str) -> Mail {
    Mail::Input(Input::Prompt {
        client: CLIENT.into(),
        key,
        text: text.into(),
        origin: InputOrigin::View,
    })
}

fn replied(request: u64, exchange: Exchange) -> Mail {
    Mail::Input(Input::Replied {
        request,
        exchange: Box::new(exchange),
    })
}

/// How many whole records the file holds right now, read as a stranger.
fn lines(path: &Path) -> usize {
    let bytes = fs::read(path).unwrap();
    bytes.iter().filter(|byte| **byte == b'\n').count()
}

fn kind(record: &Record) -> String {
    let value = serde_json::to_value(record).unwrap();
    let name = value["type"].as_str().unwrap().to_owned();

    let detail = match record {
        Record::Message { message, .. } => match &message.result {
            Some(result) => {
                let status = serde_json::to_value(result.status).unwrap();
                let reason = serde_json::to_value(result.reason).unwrap();
                reason.as_str().or(status.as_str()).unwrap().to_owned()
            }
            None => value["message"]["role"].as_str().unwrap().to_owned(),
        },
        Record::Done(_) => value["outcome"].as_str().unwrap().to_owned(),
        _ => return name,
    };

    format!("{name}:{detail}")
}

/// Workers that do nothing but note what they were asked, and how much of
/// the log a stranger could read at that moment.
#[derive(Default)]
struct Notes {
    path: PathBuf,
    asked: Vec<Asked>,
    /// What to answer a request with at once, from inside the call.
    script: Vec<Exchange>,
}

#[derive(Debug, PartialEq, Eq)]
enum Asked {
    Request {
        id: u64,
        messages: usize,
        on_disk: usize,
    },
    Abort(u64),
    Run {
        call: String,
        on_disk: usize,
    },
    Kill(String),
}

impl Notes {
    fn at(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            ..Self::default()
        }
    }
}

impl Workers for Notes {
    fn request(&mut self, id: u64, request: Request, back: Handle) {
        self.asked.push(Asked::Request {
            id,
            messages: request.messages.len(),
            on_disk: lines(&self.path),
        });

        if !self.script.is_empty() {
            let exchange = Box::new(self.script.remove(0));
            back.send(Input::Replied {
                request: id,
                exchange,
            });
        }
    }

    fn abort(&mut self, id: u64) {
        self.asked.push(Asked::Abort(id));
    }

    fn consult(&mut self, _: String, _: Argv, _: Value, _: Handle) {
        unreachable!("no policy program is configured");
    }

    fn run(&mut self, request: ToolRequest, _: Handle) {
        self.asked.push(Asked::Run {
            call: request.call().to_owned(),
            on_disk: lines(&self.path),
        });
    }

    fn kill(&mut self, call: &str) {
        self.asked.push(Asked::Kill(call.to_owned()));
    }
}

fn create(dir: &Dir) -> Actor<Notes> {
    let path = dir.log();
    let (actor, _mailbox) = Actor::create(&dir.0, &opening(), config(), Notes::at(&path)).unwrap();
    actor
}

fn open(dir: &Dir, ms: u64) -> Actor<Notes> {
    let path = dir.log();
    let (actor, _mailbox) = Actor::open(&dir.0, config(), Notes::at(&path), now(ms)).unwrap();
    actor
}

fn subscribe(actor: &mut Actor<Notes>, room: usize) -> Receiver<Event> {
    let (view, events) = sync_channel(room);
    assert!(actor.deliver(Mail::Subscribe(view), now(0)));
    events
}

/// One word per event, as a view would log them.
fn seen(events: &Receiver<Event>) -> Vec<String> {
    events
        .try_iter()
        .map(|event| match event {
            Event::Head { next, status, .. } => {
                format!("head:{next}:{}", phase(&status))
            }
            Event::Record { seq, record } => format!("{seq}:{}", kind(&record)),
            Event::Live(_) => "live".into(),
            Event::Status(status) => format!("status:{}", phase(&status)),
            Event::Refused { error, .. } => format!("refused:{error}"),
            Event::Fault(error) => format!("fault:{error}"),
        })
        .collect()
}

fn phase(status: &Option<lh_core::status::Status>) -> String {
    match status {
        Some(status) => {
            let phase = serde_json::to_value(status.phase).unwrap();
            phase.as_str().unwrap().to_owned()
        }
        None => "idle".into(),
    }
}

fn read(actor: &mut Actor<Notes>, from: u64, limit: usize) -> Vec<String> {
    let (reply, records) = channel();
    actor.deliver(Mail::Read { from, limit, reply }, now(0));

    let records = records.recv().unwrap().unwrap();
    records.iter().map(kind).collect()
}

#[test]
fn nothing_leaves_before_it_is_written() {
    let dir = Dir::new();
    let mut actor = create(&dir);
    let events = subscribe(&mut actor, 64);

    assert!(actor.deliver(prompt(1, "hello"), now(1_000)));

    // The request saw the prompt's three records in the file already.
    assert_eq!(
        actor.workers().asked,
        [Asked::Request {
            id: 1,
            messages: 1,
            on_disk: 5
        }]
    );
    assert_eq!(
        seen(&events),
        [
            "head:2:idle",
            "2:input",
            "3:started",
            "4:message:user",
            "status:requested"
        ]
    );

    assert!(actor.deliver(replied(1, answer("hi")), now(1_500)));

    assert_eq!(
        seen(&events),
        [
            "5:attempt",
            "6:message:assistant",
            "7:done:completed",
            "status:idle"
        ]
    );
    assert_eq!(lines(&dir.log()), 8);
}

#[test]
fn a_view_pages_the_history() {
    let dir = Dir::new();
    let mut actor = create(&dir);

    actor.deliver(prompt(1, "hello"), now(1_000));
    actor.deliver(replied(1, answer("hi")), now(1_500));

    assert_eq!(read(&mut actor, 0, 2), ["session", "frame"]);
    assert_eq!(
        read(&mut actor, 6, 100),
        ["message:assistant", "done:completed"]
    );
    assert_eq!(read(&mut actor, 8, 100), [] as [&str; 0]);
    assert_eq!(read(&mut actor, 900, 100), [] as [&str; 0]);
}

#[test]
fn a_reopened_session_goes_on() {
    let dir = Dir::new();

    let mut actor = create(&dir);
    actor.deliver(prompt(1, "hello"), now(1_000));
    actor.deliver(replied(1, answer("hi")), now(1_500));
    drop(actor);

    let mut actor = open(&dir, 9_000);
    assert_eq!(actor.workers().asked, []);
    assert!(actor.machine().status(now(9_000).at).is_none());

    // The second turn sends the first one's two messages and its own.
    actor.deliver(prompt(2, "again"), now(9_100));
    assert_eq!(
        actor.workers().asked,
        [Asked::Request {
            id: 1,
            messages: 3,
            on_disk: 11
        }]
    );
}

#[test]
fn a_log_has_one_owner() {
    let dir = Dir::new();
    let actor = create(&dir);

    let second = Log::open(&dir.0).map(|_| ());
    assert_eq!(second.unwrap_err().name(), "SessionBusy");

    drop(actor);
    assert!(Log::open(&dir.0).is_ok());
}

#[test]
fn a_torn_last_line_is_cut_off() {
    let dir = Dir::new();
    drop(create(&dir));

    let whole = fs::read(dir.log()).unwrap();
    let mut file = fs::OpenOptions::new().append(true).open(dir.log()).unwrap();
    file.write_all(br#"{"type":"input","text":"hel"#).unwrap();
    drop(file);

    let mut actor = open(&dir, 1_000);
    assert_eq!(fs::read(dir.log()).unwrap(), whole);

    // And the next record starts on a line of its own.
    actor.deliver(prompt(1, "hello"), now(1_000));
    drop(actor);
    assert_eq!(Log::open(&dir.0).unwrap().1.len(), 5);
}

#[test]
fn a_broken_line_inside_fails_the_open() {
    let dir = Dir::new();
    drop(create(&dir));

    let mut file = fs::OpenOptions::new().append(true).open(dir.log()).unwrap();
    file.write_all(b"{\"type\":\"inp\n").unwrap();
    drop(file);

    let error = Log::open(&dir.0).map(|_| ()).unwrap_err();
    assert!(
        error.report(false).contains("record"),
        "{}",
        error.report(false)
    );
    assert_eq!(lines(&dir.log()), 3, "nothing was cut");
}

#[test]
fn a_crash_inside_a_command_is_told_to_the_model() {
    let dir = Dir::new();

    let mut actor = create(&dir);
    actor.deliver(prompt(1, "list"), now(1_000));
    actor.deliver(replied(1, calls(&[("a", "ls"), ("b", "pwd")])), now(1_500));

    assert_eq!(
        actor.workers().asked[1..],
        [Asked::Run {
            call: "a".into(),
            on_disk: 9
        }]
    );
    // The process dies here: the command's fate is unknown.
    drop(actor);

    let mut actor = open(&dir, 60_000);
    assert_eq!(actor.workers().asked, [], "a recovered turn runs nothing");
    assert_eq!(
        read(&mut actor, 7, 100),
        [
            "policy",
            "policy",
            "message:interrupted",
            "message:not_run",
            "done:failed"
        ]
    );
    drop(actor);

    // Recovery is a fixed point: a second start adds nothing.
    let before = lines(&dir.log());
    drop(open(&dir, 70_000));
    assert_eq!(lines(&dir.log()), before);
}

#[test]
fn a_view_that_falls_behind_is_dropped() {
    let dir = Dir::new();
    let mut actor = create(&dir);

    let slow = subscribe(&mut actor, 2);
    let fast = subscribe(&mut actor, 64);

    actor.deliver(prompt(1, "hello"), now(1_000));
    actor.deliver(replied(1, answer("hi")), now(1_500));

    // The slow view holds its head and one record, and hears no more.
    assert_eq!(seen(&slow), ["head:2:idle", "2:input"]);
    assert_eq!(seen(&fast).len(), 9);

    // It comes back from the record after the last one it holds.
    assert_eq!(read(&mut actor, 3, 2), ["started", "message:user"]);
}

#[test]
fn a_thread_runs_the_session_until_it_is_closed() {
    let dir = Dir::new();
    let path = dir.log();

    let mut notes = Notes::at(&path);
    notes.script = vec![answer("hi")];

    let (actor, mailbox) = Actor::create(&dir.0, &opening(), config(), notes).unwrap();
    let handle = actor.handle();

    let (view, events) = sync_channel(64);
    handle.mail(Mail::Subscribe(view));
    handle.mail(prompt(1, "hello"));

    let session = thread::spawn(move || actor.run(mailbox, || now(1_000)));

    let done = events.iter().find_map(|event| match event {
        Event::Record { seq, record } if matches!(*record, Record::Done(_)) => Some(seq),
        _ => None,
    });
    assert_eq!(done, Some(7));

    handle.mail(Mail::Close);
    session.join().unwrap();
    assert!(!handle.send(Input::Stop), "the session is gone");

    // Its lock went with it.
    let reopened = Actor::open(&dir.0, config(), Notes::at(&path), now(2_000));
    assert!(reopened.is_ok());
}

#[test]
fn a_session_must_begin_with_its_header() {
    let dir = Dir::new();
    let path = dir.log();

    let headless = &opening()[1..];
    let refused = Actor::create(&dir.0, headless, config(), Notes::at(&path));

    assert!(refused.is_err());
    assert!(!path.exists(), "a refused opening leaves no file");
}

/// Gives a mirror what came for it, and reads back whatever it then wants:
/// with `more`, all the way to the log's beginning.
fn catch_up(actor: &mut Actor<Notes>, events: &Receiver<Event>, mirror: &mut Mirror, more: bool) {
    for event in events.try_iter() {
        mirror.apply(event);
    }

    while let Some(Want::Read { from, limit }) = mirror.want(more) {
        let (reply, records) = channel();
        actor.deliver(Mail::Read { from, limit, reply }, now(0));

        let records = records.recv().unwrap().unwrap();
        mirror.page(from, records.into_iter().map(Arc::new).collect());
    }
}

#[test]
fn a_view_that_joins_late_holds_what_one_there_from_the_start_does() {
    let dir = Dir::new();
    let mut actor = create(&dir);

    let early_events = subscribe(&mut actor, 64);
    let mut early = Mirror::new(4);

    actor.deliver(prompt(1, "hello"), now(1_000));
    actor.deliver(replied(1, answer("hi")), now(1_500));
    actor.deliver(prompt(2, "and now?"), now(2_000));
    actor.deliver(prompt(3, "wait"), now(2_100));

    let delta = |text: &str| {
        Mail::Input(Input::Delta {
            request: 2,
            delta: Delta::Text(text.into()),
        })
    };
    actor.deliver(delta("he"), now(2_200));

    // It joins while the second reply streams, and reads back in pages.
    let late_events = subscribe(&mut actor, 64);
    let mut late = Mirror::new(4);

    actor.deliver(delta("llo"), now(2_300));

    catch_up(&mut actor, &early_events, &mut early, false);
    catch_up(&mut actor, &late_events, &mut late, false);

    // A page of four was enough to show the turn that runs.
    assert_eq!(late.history().first(), 8);
    assert_eq!(late.history().nodes().len(), 1);
    assert_eq!(late.stream.text, "hello");

    // The user scrolls up.
    catch_up(&mut actor, &late_events, &mut late, true);

    for mirror in [&early, &late] {
        assert_eq!(mirror.stream.text, "hello");
        assert_eq!(mirror.glance.model, "m");
        assert_eq!(mirror.glance.turns, 2);
        assert_eq!(mirror.glance.queue.len(), 1, "the third prompt waits");
        assert_eq!(phase(&mirror.status), "generating");

        let turns = mirror.history().nodes();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1].children.len(), 1, "the prompt, and no reply yet");
    }
    assert_eq!(early.glance, late.glance);
    assert_eq!(&late.glance, actor.machine().state().glance());
    assert_eq!(
        early.history().first(),
        2,
        "it was there from the first turn on"
    );
    assert_eq!(late.history().first(), 0, "it read back all of it");

    // The reply lands: the stream is the record now.
    actor.deliver(replied(2, answer("hello")), now(2_400));
    catch_up(&mut actor, &late_events, &mut late, false);

    assert!(late.stream.is_empty());
    assert!(late.glance.queue.is_empty());
    // The prompt, the reply, and the prompt that waited: it joined the turn.
    assert_eq!(late.history().nodes()[1].children.len(), 3);
}
