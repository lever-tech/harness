//! One session's actor over a real file, with workers that only take notes.
use lh_core::time::Wall;
use lh_core::{
    argv::{Argv, Shell},
    conversation::{Call, Message, Prompt, Role},
    error::{Error, Result},
};
use lh_daemon::{
    actor::{Actor, Handle, Mail, Remade, Taken, Workers},
    log::Log,
};
use lh_session::{
    client::{Mirror, WantStep},
    fold::State,
    machine::{Delta, Exchange, Input, Job, Request, settings::SettingsChange},
    protocol::{Event, Up},
    record::Record,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{Receiver, channel, sync_channel},
    },
    thread,
};

use super::common::*;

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
        // What the session works with, said by nobody: a first turn's
        // first record.
        Record::Message { message, .. } if message.prompt == Some(Prompt::Note) => {
            return "note".to_owned();
        }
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
    Remake(String),
    /// A shell, where it runs now and where it ran before.
    Launch {
        name: String,
        current: Option<PathBuf>,
        previous: Option<PathBuf>,
    },
    Accept(bool),
    Adopt,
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

    fn freeze(
        &mut self,
        _: String,
        _: Vec<lh_session::machine::Outside>,
        _: std::sync::Arc<lh_core::grant::Grant>,
        _: Handle,
    ) {
        unreachable!("no outside input is configured");
    }

    fn run(&mut self, request: Job, _: Handle) {
        self.asked.push(Asked::Run {
            call: request.request.call().to_owned(),
            on_disk: lines(&self.path),
        });
    }

    fn kill(&mut self, call: &str) {
        self.asked.push(Asked::Kill(call.to_owned()));
    }

    /// A profile is its name as the model, but for `nosuch`, which there
    /// is not, and `broken`, whose frame no session can take. A model named
    /// is the frame's model, and `nosuch` is not one either.
    fn remake(&mut self, profile: &str, model: Option<&str>, state: &State) -> Result<Remade> {
        self.asked.push(Asked::Remake(profile.into()));

        if model == Some("nosuch") {
            return Err(Error::new("UnknownModel"));
        }

        if profile == "nosuch" {
            return Err(Error::new("UnknownProfile"));
        }

        let mut frame = state.frame().unwrap().clone();
        // A model named is the frame's, the empty name is the profile's own
        // again, and none is the one the frame already has.
        frame.model = match model.filter(|model| !model.is_empty()) {
            Some(model) => model.into(),
            None => match profile {
                "broken" => String::new(),
                profile => profile.into(),
            },
        };

        let mut config = config();
        config.grant.own.profile = profile.into();

        let effort = config.default_effort;
        Ok(Remade {
            frame,
            config,
            effort,
            shells: state.shells().to_vec(),
            agent_descriptions: Default::default(),
        })
    }

    /// A shell runs where the words say, read from where it runs now, and
    /// a target of `-` where it ran before.
    fn launch(
        &mut self,
        name: &str,
        words: &[String],
        current_cwd: Option<&Path>,
        previous_cwd: Option<&Path>,
        state: &State,
    ) -> Result<Shell> {
        self.asked.push(Asked::Launch {
            name: name.into(),
            current: current_cwd.map(Path::to_path_buf),
            previous: previous_cwd.map(Path::to_path_buf),
        });

        let shell = state.shell(name).ok_or(Error::new("UnknownShell"))?;
        let target = words.join(" ");
        let cwd = match target.as_str() {
            "" => shell.cwd.clone(),
            "-" => previous_cwd.map(Path::to_path_buf),
            target => Some(current_cwd.unwrap_or(Path::new("/")).join(target)),
        };

        Ok(Shell {
            cwd,
            ..shell.clone()
        })
    }

    fn accept_remake(&mut self, accepted: bool) {
        self.asked.push(Asked::Accept(accepted));
    }

    fn adopt(&mut self) {
        self.asked.push(Asked::Adopt);
    }

    /// A file holds its own name, but for `nosuch`, which there is not.
    fn loaded(
        &mut self,
        prompt: &mut String,
        _files: &mut Vec<lh_core::media::Media>,
        load: &[String],
        attached: &[lh_session::protocol::Attached],
    ) -> Result<()> {
        for file in attached {
            *prompt += &format!("\n\n{}", file.name);
        }
        for name in load {
            if name == "nosuch" {
                return Err(Error::new("UnknownMount"));
            }
            *prompt += &format!("\n\n{name}");
        }
        Ok(())
    }
}

fn create(dir: &Dir) -> Actor<Notes> {
    let path = dir.log();
    let (actor, _mailbox) =
        Actor::create(&dir.0, &opening(), config(), Notes::at(&path), now(0)).unwrap();
    actor
}

/// A new session's actor, in a directory of its own.
fn actor() -> (Dir, Actor<Notes>) {
    let dir = Dir::new();
    let actor = create(&dir);
    (dir, actor)
}

fn open(dir: &Dir, ms: u64) -> Actor<Notes> {
    let path = dir.log();
    let (actor, _mailbox) = Actor::open(&dir.0, config(), Notes::at(&path), now(ms)).unwrap();
    actor
}

fn subscribe(actor: &mut Actor<Notes>, room: usize) -> Receiver<Event> {
    let (view, events) = sync_channel(room);
    assert!(actor.deliver(
        Mail::Subscribe {
            after: None,
            view: view.into()
        },
        now(0)
    ));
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
            Event::Status { status, .. } => format!("status:{}", phase(&status)),
            Event::Draft { text, .. } => format!("draft:{text}"),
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

fn read_before(actor: &mut Actor<Notes>, before: u64, limit: usize) -> (u64, Vec<String>) {
    let (reply, records) = channel();
    actor.deliver(
        Mail::Read {
            before,
            limit,
            reply: reply.into(),
        },
        now(0),
    );

    let (from, records) = records.recv().unwrap().unwrap();
    (from, records.iter().map(kind).collect())
}

#[test]
fn nothing_leaves_before_it_is_written() {
    let (dir, mut actor) = actor();
    let events = subscribe(&mut actor, 64);

    assert!(actor.deliver(prompt(1, "hello"), now(1_000)));

    // The request saw the turn's four records in the file already.
    assert_eq!(
        actor.workers().asked,
        [Asked::Request {
            id: 1,
            messages: 2,
            on_disk: 7
        }]
    );
    assert_eq!(
        seen(&events),
        [
            "head:3:idle",
            "3:input",
            "4:started",
            "5:note",
            "6:message:user",
            "status:requested"
        ]
    );

    assert!(actor.deliver(replied(1, answer("hi")), now(1_500)));

    assert_eq!(
        seen(&events),
        [
            "7:attempt",
            "8:message:assistant",
            "9:done:completed",
            "status:idle"
        ]
    );
    assert_eq!(lines(&dir.log()), 10);
}

#[test]
fn a_view_pages_the_history() {
    let (_dir, mut actor) = actor();

    actor.deliver(prompt(1, "hello"), now(1_000));
    actor.deliver(replied(1, answer("hi")), now(1_500));

    assert_eq!(
        read_before(&mut actor, 2, 2),
        (0, vec!["session".into(), "frame".into()])
    );
    assert_eq!(
        read_before(&mut actor, 10, 2),
        (8, vec!["message:assistant".into(), "done:completed".into()])
    );
    assert_eq!(read_before(&mut actor, 0, 100), (0, Vec::<String>::new()));
    assert_eq!(
        read_before(&mut actor, 900, 2),
        (8, vec!["message:assistant".into(), "done:completed".into()])
    );
}

#[test]
fn a_reopened_session_goes_on() {
    let (dir, mut actor) = actor();
    actor.deliver(prompt(1, "hello"), now(1_000));
    actor.deliver(replied(1, answer("hi")), now(1_500));
    drop(actor);

    let mut actor = open(&dir, 9_000);
    assert_eq!(actor.workers().asked, []);
    assert!(actor.machine().status(now(9_000).at).is_none());

    // The second turn sends the first one's three messages and its own,
    // and says again nothing of what the session works with.
    actor.deliver(prompt(2, "again"), now(9_100));
    assert_eq!(
        actor.workers().asked,
        [Asked::Request {
            id: 1,
            messages: 4,
            on_disk: 13
        }]
    );
}

#[test]
fn a_log_has_one_owner() {
    let (dir, actor) = actor();

    let second = Log::open(&dir.0).map(|_| ());
    assert_eq!(second.unwrap_err().name(), "SessionBusy");

    drop(actor);
    assert!(Log::open(&dir.0).is_ok());
}

/// A session that says it has gone has given up its log: the registry starts
/// it again for the mail that came while it left, and a log the owner that
/// left still held would answer that start with `SessionBusy`.
#[test]
fn a_session_that_has_gone_holds_no_log() {
    for mail in [Mail::Retire, Mail::Close] {
        let (dir, mut actor) = actor();

        // Idle, and nobody viewing it: the mail that ends it is enough.
        assert!(!actor.deliver(mail, now(0)));
        assert!(Log::open(&dir.0).is_ok());
    }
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
    assert_eq!(Log::open(&dir.0).unwrap().1.len(), 7);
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
    assert_eq!(lines(&dir.log()), 4, "nothing was cut");
}

#[test]
fn a_crash_inside_a_command_is_told_to_the_model() {
    let (dir, mut actor) = actor();
    actor.deliver(prompt(1, "list"), now(1_000));
    actor.deliver(replied(1, calls(&[("a", "ls"), ("b", "pwd")])), now(1_500));

    assert_eq!(
        actor.workers().asked[1..],
        [Asked::Run {
            call: "a".into(),
            on_disk: 10
        }]
    );
    // The process dies here: the command's fate is unknown.
    drop(actor);

    let mut actor = open(&dir, 60_000);
    assert_eq!(actor.workers().asked, [], "a recovered turn runs nothing");
    assert_eq!(
        read_before(&mut actor, 13, 4),
        (
            9,
            vec![
                "policy".into(),
                "message:interrupted".into(),
                "message:not_run".into(),
                "done:failed".into(),
            ]
        )
    );
    drop(actor);

    // Recovery is a fixed point: a second start adds nothing.
    let before = lines(&dir.log());
    drop(open(&dir, 70_000));
    assert_eq!(lines(&dir.log()), before);
}

#[test]
fn a_view_that_falls_behind_is_dropped() {
    let (_dir, mut actor) = actor();

    let slow = subscribe(&mut actor, 2);
    let fast = subscribe(&mut actor, 64);

    actor.deliver(prompt(1, "hello"), now(1_000));
    actor.deliver(replied(1, answer("hi")), now(1_500));

    // The slow view holds its head and one record, and hears no more.
    assert_eq!(seen(&slow), ["head:3:idle", "3:input"]);
    assert_eq!(seen(&fast).len(), 10);

    // It comes back by reading backward before record 6.
    assert_eq!(
        read_before(&mut actor, 6, 2),
        (4, vec!["started".into(), "note".into()])
    );
}

#[test]
fn a_thread_runs_the_session_until_it_is_closed() {
    let dir = Dir::new();
    let path = dir.log();

    let mut notes = Notes::at(&path);
    notes.script = vec![answer("hi")];

    let (actor, mailbox) = Actor::create(&dir.0, &opening(), config(), notes, now(0)).unwrap();
    let handle = actor.handle();

    let (view, events) = sync_channel(64);
    assert!(
        handle
            .mail(Mail::Subscribe {
                after: None,
                view: view.into()
            })
            .is_ok()
    );
    assert!(handle.mail(prompt(1, "hello")).is_ok());

    let session = thread::spawn(move || actor.run(mailbox, || now(1_000)));

    let done = events.iter().find_map(|event| match event {
        Event::Record { seq, record } if matches!(*record, Record::Done(_)) => Some(seq),
        _ => None,
    });
    assert_eq!(done, Some(9));

    assert!(handle.mail(Mail::Close).is_ok());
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
    let refused = Actor::create(&dir.0, headless, config(), Notes::at(&path), now(0));

    assert!(refused.is_err());
    assert!(!path.exists(), "a refused opening leaves no file");
}

/// Gives a mirror what came for it, and reads back whatever it then wants:
/// with `more`, all the way to the log's beginning.
fn catch_up(actor: &mut Actor<Notes>, events: &Receiver<Event>, mirror: &mut Mirror, more: bool) {
    for event in events.try_iter() {
        mirror.apply(event, None, 0, 0);
    }

    let mut tag = 0;

    while let WantStep::Send(Up::Read { before, limit, .. }) = mirror.want(&mut tag, more) {
        let (reply, records) = channel();
        actor.deliver(
            Mail::Read {
                before,
                limit,
                reply: reply.into(),
            },
            now(0),
        );

        let (from, records) = records.recv().unwrap().unwrap();
        mirror.page(
            tag,
            from,
            records.into_iter().map(Arc::new).collect(),
            None,
            0,
        );
    }
}

#[test]
fn a_view_that_joins_late_holds_what_one_there_from_the_start_does() {
    let (_dir, mut actor) = actor();

    let early_events = subscribe(&mut actor, 64);
    let mut early = Mirror::new("s").paged(4);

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
    let mut late = Mirror::new("s").paged(4);

    actor.deliver(delta("llo"), now(2_300));

    catch_up(&mut actor, &early_events, &mut early, false);
    catch_up(&mut actor, &late_events, &mut late, false);

    // A page of four was enough to show the turn that runs.
    assert_eq!(late.history().first(), 10);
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

    // What the owner sends names this host's home; a glance folded from the
    // log's own records never holds it.
    let mut sent = late.glance.clone();
    sent.home = None;
    assert_eq!(&sent, actor.machine().state().glance());
    assert_eq!(
        early.history().first(),
        3,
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

#[test]
fn reopening_sweeps_only_unfinished_objects() {
    let dir = Dir::new();
    drop(create(&dir));
    let objects = lh_host::objects::Objects::open(dir.0.path()).unwrap();
    let value = objects
        .put(
            b"kept",
            lh_core::value::VALUE_LIMIT,
            lh_core::value::Kind::Bytes,
        )
        .unwrap();
    let unfinished = objects
        .path(&value.id)
        .parent()
        .unwrap()
        .join("tmp-crashed");
    fs::write(&unfinished, b"unfinished").unwrap();

    drop(open(&dir, 1_000));

    assert!(!unfinished.exists());
    objects.verify(&value).unwrap();
}

#[test]
fn a_profile_is_read_by_the_workers_and_taken_up_only_once_the_session_has_it() {
    let (dir, mut actor) = actor();
    let (taken, events) = channel();
    let profile = |name: &str| {
        let change = SettingsChange {
            profile: Some(name.into()),
            ..SettingsChange::default()
        };
        let input = Input::Settings {
            change: Box::new(change),
        };

        Mail::Submit {
            input,
            load: Vec::new(),
            attached: Vec::new(),
            taken: taken.clone().into(),
            uploads: Vec::new(),
            mark: 0,
        }
    };
    let shell = |name: &str, words: &[&str]| {
        let words = words.iter().map(|word| (*word).to_owned()).collect();
        let change = SettingsChange {
            shell: Some((name.into(), words)),
            ..SettingsChange::default()
        };
        let input = Input::Settings {
            change: Box::new(change),
        };

        Mail::Submit {
            input,
            load: Vec::new(),
            attached: Vec::new(),
            taken: taken.clone().into(),
            uploads: Vec::new(),
            mark: 0,
        }
    };
    let asked = |actor: &mut Actor<Notes>| std::mem::take(&mut actor.workers().asked);
    let lines_of = |dir: &Dir| lines(&dir.log());

    // Whoever sent a change hears what came of it.
    let refused = |events: &Receiver<Taken>| events.try_recv().unwrap().err().map(|e| e.code);

    // A profile change while a request is in flight is resolved and deferred
    // until the step finishes, then adopted without refusing.
    actor.deliver(prompt(1, "hello"), now(1_000));
    asked(&mut actor);
    actor.deliver(profile("mid"), now(1_100));
    assert_eq!(
        asked(&mut actor),
        [Asked::Remake("mid".into()), Asked::Accept(true)]
    );
    assert_eq!(refused(&events), None);
    assert!(actor.machine().settings_pending());
    actor.deliver(replied(1, answer("hi")), now(1_500));
    assert_eq!(asked(&mut actor), [Asked::Adopt]);
    assert!(!actor.machine().settings_pending());
    assert_eq!(actor.machine().state().glance().profile, "mid");

    // What the workers cannot read is refused in their words.
    actor.deliver(profile("nosuch"), now(2_000));
    let nosuch = [Asked::Remake("nosuch".into()), Asked::Accept(false)];
    assert_eq!(asked(&mut actor), nosuch);
    assert_eq!(refused(&events).as_deref(), Some("UnknownProfile"));

    // What the session does not take, the workers do not take up.
    let end = lines(&dir.log());
    actor.deliver(profile("broken"), now(2_100));
    let broken = [Asked::Remake("broken".into()), Asked::Accept(false)];
    assert_eq!(asked(&mut actor), broken);
    assert_eq!(refused(&events).as_deref(), Some("InvalidRecord"));
    assert_eq!(lines(&dir.log()), end);

    actor.deliver(profile("other"), now(2_200));
    let taken = [
        Asked::Remake("other".into()),
        Asked::Accept(true),
        Asked::Adopt,
    ];
    assert_eq!(asked(&mut actor), taken);
    assert_eq!(refused(&events), None);

    let glance = actor.machine().state().glance();
    assert_eq!(
        (glance.profile.as_str(), glance.model.as_str()),
        ("other", "other")
    );
    assert_eq!(
        actor.machine().state().grant().unwrap().own.profile,
        "other"
    );

    // A shell is named with where it runs from now on: what the workers
    // resolve is what the session takes.
    let launched = |name: &str, (current, previous): (Option<&str>, Option<&str>), taken| {
        let found = Asked::Launch {
            name: name.into(),
            current: current.map(PathBuf::from),
            previous: previous.map(PathBuf::from),
        };

        [found, Asked::Accept(taken)]
    };
    let cwd = |actor: &Actor<Notes>| {
        let shells = actor.machine().state().shells();
        let shell = shells.first().expect("a shell");

        shell.cwd.clone()
    };

    actor.deliver(shell("shell", &["/srv"]), now(2_300));
    assert_eq!(asked(&mut actor), launched("shell", (None, None), true));
    assert_eq!(refused(&events), None);
    assert_eq!(cwd(&actor), Some(PathBuf::from("/srv")));

    // A shell that moved keeps the directory it ran in before, which is
    // where a target of `-` goes back to.
    actor.deliver(shell("shell", &["/opt"]), now(2_400));
    let moved = (Some("/srv"), None);
    assert_eq!(asked(&mut actor), launched("shell", moved, true));
    assert_eq!(refused(&events), None);
    assert_eq!(cwd(&actor), Some(PathBuf::from("/opt")));

    actor.deliver(shell("shell", &["-"]), now(2_500));
    let back = (Some("/opt"), Some("/srv"));
    assert_eq!(asked(&mut actor), launched("shell", back, true));
    assert_eq!(refused(&events), None);
    assert_eq!(cwd(&actor), Some(PathBuf::from("/srv")));

    // A shell the session lacks changes nothing.
    let end = lines_of(&dir);
    actor.deliver(shell("db", &["psql"]), now(2_600));
    assert_eq!(asked(&mut actor), launched("db", (None, None), false));
    assert_eq!(refused(&events).as_deref(), Some("UnknownShell"));
    assert_eq!(lines_of(&dir), end);

    // The next request is the new profile's.
    actor.deliver(prompt(10, "again"), now(3_000));
    assert!(matches!(
        asked(&mut actor)[..],
        [Asked::Request { id: 2, .. }]
    ));
}

#[test]
fn a_parent_hears_that_its_message_was_not_taken() {
    let (dir, mut actor) = actor();
    let events = subscribe(&mut actor, 64);
    let (sender, taken) = channel();

    let Mail::Input(Input::Prompt { text, .. }) = prompt(1, "work") else {
        panic!("a prompt")
    };
    let dispatch = lh_core::record::Dispatch {
        turn: 1,
        tool_call_id: "call".into(),
        parent_bytes: 7,
    };

    // A parent that brings no grant may start nothing here.
    let input = Input::Prompt {
        own: None,
        attended: false,
        client: lh_session::protocol::PARENT_CLIENT.into(),
        key: 7,
        text,
        files: Vec::new(),
        origin: lh_core::record::InputOrigin::Parent { dispatch },
        grant: None,
    };
    let mail = Mail::Submit {
        input,
        load: Vec::new(),
        attached: Vec::new(),
        taken: sender.into(),
        uploads: Vec::new(),
        mark: 0,
    };

    let end = lines(&dir.log());
    actor.deliver(mail, now(1_000));

    let why = taken.try_recv().unwrap().unwrap_err();
    assert!(why.code.starts_with("NotStartable"), "{why}");
    assert_eq!(lines(&dir.log()), end);
    assert_eq!(seen(&events), ["head:3:idle"]);
}

#[test]
fn a_prompt_sent_with_files_is_kept_with_their_text_or_refused() {
    let (dir, mut actor) = actor();
    let events = subscribe(&mut actor, 64);
    let (sender, taken) = channel();
    let sent = |actor: &mut Actor<Notes>, key, load: &[&str]| {
        let Mail::Input(input) = prompt(key, "hello") else {
            panic!("a prompt")
        };
        let mail = Mail::Submit {
            input,
            load: load.iter().map(|name| (*name).to_owned()).collect(),
            attached: Vec::new(),
            taken: sender.clone().into(),
            uploads: Vec::new(),
            mark: 0,
        };

        actor.deliver(mail, now(1_000 * key));
    };

    // Nothing of a prompt is taken when a file of it cannot be read.
    let end = lines(&dir.log());
    sent(&mut actor, 1, &["a/b", "nosuch"]);
    assert_eq!(lines(&dir.log()), end);
    // Only the sender hears of it: a view is told what happened.
    assert_eq!(seen(&events), ["head:3:idle"]);
    assert_eq!(taken.try_recv().unwrap().unwrap_err().code, "UnknownMount");
    assert!(actor.workers().asked.is_empty());

    // What is kept is what the model reads.
    sent(&mut actor, 2, &["a/b", "c/d"]);
    assert_eq!(taken.try_recv().unwrap(), Ok(()));
    let (_log, records) = {
        drop(actor);
        Log::open(&dir.0).unwrap()
    };
    // And which of it the person wrote is kept beside it, for the queue
    // and for the context alike.
    let texts: Vec<_> = (records.iter())
        .filter_map(|record| match record {
            Record::Input(input) => Some((input.text.as_str(), input.own)),
            Record::Message { message, .. } if message.typed() => {
                Some((message.content.as_deref()?, message.own))
            }
            _ => None,
        })
        .collect();
    let whole = ("hello\n\na/b\n\nc/d", Some(5));
    assert_eq!(texts, [whole, whole]);
}

#[test]
fn a_prompt_sent_with_an_upload_keeps_what_the_person_wrote_and_hands_it_back_alone() {
    let (dir, mut actor) = actor();
    let (sender, taken) = channel();
    let file = lh_session::protocol::Attached {
        id: "a".repeat(64),
        name: "shot.png".into(),
    };
    let submit = |actor: &mut Actor<Notes>, key, text: &'static str| {
        let Mail::Input(input) = prompt(key, text) else {
            panic!("a prompt")
        };
        let mail = Mail::Submit {
            input,
            load: Vec::new(),
            attached: vec![file.clone()],
            taken: sender.clone().into(),
            uploads: Vec::new(),
            mark: 0,
        };

        actor.deliver(mail, now(1_000 * key));
    };

    // The first begins the turn; the second waits in the queue.
    submit(&mut actor, 1, "hello");
    assert_eq!(taken.try_recv().unwrap(), Ok(()));
    submit(&mut actor, 2, "again");
    assert_eq!(taken.try_recv().unwrap(), Ok(()));

    // The queued one is taken back: the record keeps the bytes the person
    // wrote, and the rest is what the session added to them.
    actor.deliver(Mail::Input(Input::Withdraw { inputs: vec![2] }), now(3_000));

    let (_log, records) = {
        drop(actor);
        Log::open(&dir.0).unwrap()
    };
    let queued = records.iter().find_map(|record| match record {
        Record::Input(input) if input.key == 2 => Some(input),
        _ => None,
    });
    let queued = queued.expect("the queued prompt");
    assert_eq!(queued.text, "again\n\nshot.png");
    assert_eq!(queued.text.get(..queued.own.unwrap()), Some("again"));

    let withdrawn = records
        .iter()
        .any(|record| matches!(record, Record::Withdrawn { inputs } if inputs == &[queued.id]));
    assert!(withdrawn, "the queued prompt was taken back");
}

#[test]
fn profile_and_shell_switches_during_a_warm_defer_and_adopt_when_warm_ends() {
    let (_dir, mut actor) = actor();
    let (taken, events) = channel();
    let (warm_done, _warm_events) = channel();

    // Complete one turn so the session has a prefix to warm.
    actor.deliver(prompt(1, "hello"), now(1_000));
    actor.deliver(replied(1, answer("hi")), now(1_500));

    // Start a warm request; the session is now busy with no active turn.
    actor.deliver(
        Mail::Warm {
            input: Input::Warm,
            done: warm_done.into(),
        },
        now(2_000),
    );
    actor.workers().asked.clear();

    let profile = Mail::Submit {
        input: Input::Settings {
            change: Box::new(SettingsChange {
                profile: Some("other".into()),
                ..SettingsChange::default()
            }),
        },
        load: Vec::new(),
        attached: Vec::new(),
        uploads: Vec::new(),
        mark: 0,
        taken: taken.clone().into(),
    };
    actor.deliver(profile, now(2_100));
    assert_eq!(
        std::mem::take(&mut actor.workers().asked),
        [Asked::Remake("other".into()), Asked::Accept(true)],
    );
    assert_eq!(events.try_recv().unwrap(), Ok(()));

    let shell = Mail::Submit {
        input: Input::Settings {
            change: Box::new(SettingsChange {
                shell: Some(("shell".into(), vec!["/srv".into()])),
                ..SettingsChange::default()
            }),
        },
        load: Vec::new(),
        attached: Vec::new(),
        uploads: Vec::new(),
        mark: 0,
        taken: taken.into(),
    };
    actor.deliver(shell, now(2_200));
    assert_eq!(
        std::mem::take(&mut actor.workers().asked),
        [
            Asked::Launch {
                name: "shell".into(),
                current: None,
                previous: None,
            },
            Asked::Accept(true),
        ],
    );
    assert_eq!(events.try_recv().unwrap(), Ok(()));
    assert!(actor.machine().settings_pending());

    // Once the warm reply returns, both deferred changes commit and adopt.
    actor.deliver(replied(2, answer("ok")), now(2_500));
    assert_eq!(std::mem::take(&mut actor.workers().asked), [Asked::Adopt]);
    assert!(!actor.machine().settings_pending());
    assert_eq!(actor.machine().state().glance().profile, "other");
    assert_eq!(
        actor
            .machine()
            .state()
            .shell("shell")
            .and_then(|s| s.cwd.as_deref()),
        Some(Path::new("/srv"))
    );
}

#[test]
fn two_hundred_records_page_in_two_round_trips() {
    use lh_session::protocol::PAGE_RECORDS;

    let (_dir, mut actor) = actor();
    let mut turn = 1u64;
    while actor.machine().state().next() < 200 {
        actor.deliver(prompt(turn, &format!("msg-{turn}")), now(turn * 100));
        actor.deliver(
            replied(turn, answer(&format!("ans-{turn}"))),
            now(turn * 100 + 50),
        );
        turn += 1;
    }
    let total = actor.machine().state().next();
    assert!(
        total >= 200 && total <= 2 * PAGE_RECORDS as u64,
        "total={total}"
    );
    let events = subscribe(&mut actor, 64);
    let mut mirror = Mirror::new("s");
    for event in events.try_iter() {
        mirror.apply(event, None, 0, 0);
    }

    let mut trips = 0usize;
    let mut tag = 0;
    while let WantStep::Send(Up::Read { before, limit, .. }) = mirror.want(&mut tag, true) {
        trips += 1;
        let (reply, records) = channel();
        actor.deliver(
            Mail::Read {
                before,
                limit,
                reply: reply.into(),
            },
            now(0),
        );
        let (from, records) = records.recv().unwrap().unwrap();
        mirror.page(
            tag,
            from,
            records.into_iter().map(Arc::new).collect(),
            None,
            0,
        );
    }

    assert_eq!(trips, 2, "200 records should page in 2 round-trips");
    assert_eq!(mirror.history().first(), 0);
    assert_eq!(mirror.history().next(), total);
}

#[test]
fn reads_keep_to_their_byte_budget_record_limit_and_line_limit() {
    use lh_core::conversation::{Message, Role};
    use lh_session::protocol::{Down, PAGE_BYTES, PAGE_RECORDS};

    let dir = Dir::new();
    let mut log = Log::create(&dir.0).unwrap();
    for record in &opening() {
        log.append(record).unwrap();
    }

    // One record near `RECORD_LIMIT`, far past `PAGE_BYTES`, then two that
    // pass it together, though far fewer than `PAGE_RECORDS`.
    let text = |fill: &str, bytes: usize| Record::Message {
        input: None,
        completions: Vec::new(),
        message: Box::new(Message::text(Role::User, fill.repeat(bytes))),
    };
    log.append(&text("a", lh_daemon::log::RECORD_LIMIT - (1 << 20)))
        .unwrap();
    log.append(&text("b", PAGE_BYTES / 2 + 1024)).unwrap();
    log.append(&text("c", PAGE_BYTES / 2 + 1024)).unwrap();
    let len = log.len();
    assert_eq!(len, 5);

    // Backward, a page holds at least one record, and fits one line.
    let mut pages = Vec::new();
    let mut before = len;
    while before > 0 {
        let (from, page) = log.read_before(before, PAGE_RECORDS, PAGE_BYTES).unwrap();
        pages.push((from, page.len()));
        let line = serde_json::to_vec(&Down::Page {
            tag: 1,
            session: "s1".into(),
            from,
            records: page.into_iter().map(Arc::new).collect(),
        })
        .unwrap();
        assert!(line.len() <= lh_daemon::socket::LINE_LIMIT);
        before = from;
    }
    assert_eq!(pages, [(4, 1), (3, 1), (2, 1), (0, 2)]);

    // A limit of zero gives an empty page where it was asked.
    let (from, page) = log.read_before(len, 0, PAGE_BYTES).unwrap();
    assert_eq!(from, len);
    assert!(page.is_empty());

    // Forward: past the end is nothing, the end is empty, and what would
    // pass the budget is refused whole.
    let after = |after: u64| {
        let read = log.read_after(after, PAGE_RECORDS, PAGE_BYTES).unwrap();
        read.map(|records| records.len())
    };
    assert_eq!(after(len + 1), None);
    assert_eq!(after(len), Some(0));
    assert_eq!(after(2), None);
    assert_eq!(after(len - 1), Some(1));
}

#[test]
fn reconnect_subscribe_catchup_preserves_usage_glance_and_history_and_resets_when_over_budget() {
    use lh_core::usage::Usage;
    use lh_session::protocol::PAGE_RECORDS;

    let (_dir, mut actor) = actor();

    let events_1 = subscribe(&mut actor, 64);
    let mut mirror = Mirror::new("s");
    catch_up(&mut actor, &events_1, &mut mirror, true);

    let mut reply_1 = answer("first");
    reply_1.usage = Some(
        Usage::parse(&serde_json::json!({"prompt_tokens": 120, "completion_tokens": 30})).unwrap(),
    );
    actor.deliver(prompt(1, "one"), now(1_000));
    actor.deliver(replied(1, reply_1), now(1_500));
    catch_up(&mut actor, &events_1, &mut mirror, true);

    let after_turn_1 = mirror.history().next();
    assert_eq!(mirror.glance.turns, 1);
    assert_eq!(mirror.glance.usage.prompt, 120);
    assert_eq!(mirror.glance.usage.completion, 30);

    // Disconnect the first subscriber, complete a second turn while offline.
    drop(events_1);
    mirror.lose();
    let mut reply_2 = answer("second");
    reply_2.usage = Some(
        Usage::parse(&serde_json::json!({"prompt_tokens": 240, "completion_tokens": 60})).unwrap(),
    );
    actor.deliver(prompt(2, "two"), now(2_000));
    actor.deliver(replied(2, reply_2), now(2_500));

    // Reconnect with `after = Some(after_turn_1)`: bounded catchup arrives in
    // Event::Head without needing any Read round-trip and without double-counting.
    let WantStep::Send(Up::Subscribe { after, .. }) = mirror.want(&mut 0, false) else {
        panic!("expected subscribe")
    };
    assert_eq!(after, Some(after_turn_1));
    let (view_2, events_2) = sync_channel(64);
    assert!(actor.deliver(
        Mail::Subscribe {
            after,
            view: view_2.into(),
        },
        now(3_000),
    ));
    for event in events_2.try_iter() {
        mirror.apply(event, None, 0, 0);
    }

    assert_eq!(
        mirror.want(&mut 0, false),
        WantStep::Idle,
        "catchup should need no Read"
    );
    assert_eq!(mirror.glance.turns, 2);
    assert_eq!(mirror.glance.usage.prompt, 360);
    assert_eq!(mirror.glance.usage.completion, 90);
    assert_eq!(mirror.history().nodes().len(), 2);
    assert_eq!(mirror.history().first(), 0);
    assert_eq!(mirror.history().next(), actor.machine().state().next());

    // Now disconnect and advance past PAGE_RECORDS so catchup is omitted and
    // Mirror falls back to resetting records and requesting a backward page.
    drop(events_2);
    mirror.lose();
    let before_gap = mirror.history().next();
    for i in 0..25u64 {
        let req = 3 + i;
        actor.deliver(prompt(10 + i, &format!("p{i}")), now(4_000 + i * 100));
        actor.deliver(replied(req, answer(&format!("a{i}"))), now(4_050 + i * 100));
    }
    assert!(actor.machine().state().next() - before_gap > PAGE_RECORDS as u64);

    let (view_3, events_3) = sync_channel(64);
    assert!(actor.deliver(
        Mail::Subscribe {
            after: Some(before_gap),
            view: view_3.into(),
        },
        now(10_000),
    ));
    for event in events_3.try_iter() {
        mirror.apply(event, None, 0, 0);
    }
    assert!(mirror.history().nodes().is_empty());
    assert!(matches!(
        mirror.want(&mut 0, false),
        WantStep::Send(Up::Read { .. })
    ));
}

#[test]
fn event_status_publishes_runtime_transitions_for_pending_settings_rewind_and_compact() {
    use lh_core::model::Effort;

    let (_dir, mut actor) = actor();
    let events = subscribe(&mut actor, 64);
    let _head: Vec<_> = events.try_iter().collect();

    let statuses = |events: &std::sync::mpsc::Receiver<Event>| {
        events
            .try_iter()
            .filter_map(|event| match event {
                Event::Status { runtime, .. } => Some(runtime),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    // Start turn 1 and change effort mid-turn: pending_settings flips true.
    actor.deliver(prompt(1, "first"), now(1_000));
    let _ = statuses(&events);

    actor.deliver(
        Mail::Input(Input::Settings {
            change: Box::new(SettingsChange {
                effort: Some(Some(Effort::High)),
                ..SettingsChange::default()
            }),
        }),
        now(1_100),
    );
    let mid = statuses(&events);
    assert!(
        mid.iter().any(|rt| rt.pending_settings),
        "mid-turn settings change must publish pending_settings = true: {mid:?}"
    );

    // Finish turn 1: pending_settings clears and can_compact becomes true.
    actor.deliver(replied(1, answer("done")), now(1_500));
    let end = statuses(&events);
    let last = end.last().expect("status after turn end");
    assert!(!last.pending_settings);
    assert!(last.can_compact);
    assert!(!last.can_continue);
    let after_turn_1 = actor.machine().state().next() - 1;

    // Compact while idle: once compaction replies, can_compact flips false.
    actor.deliver(Mail::Input(Input::Compact { focus: None }), now(2_000));
    let _ = statuses(&events);
    actor.deliver(replied(2, answer("summary")), now(2_500));
    let after_compact = statuses(&events);
    let last = after_compact.last().expect("status after compact");
    assert!(
        !last.can_compact,
        "after compaction completes, can_compact must flip false: {last:?}"
    );

    // Start turn 2 and stop it: once the aborted request settles, can_continue flips true.
    actor.deliver(prompt(2, "second"), now(3_000));
    let _ = statuses(&events);
    actor.deliver(Mail::Input(Input::Stop), now(3_100));
    let mut cancelled = answer("");
    cancelled.result = Err(lh_core::Error::new(lh_core::Error::CANCELLED));
    actor.deliver(replied(3, cancelled), now(3_200));
    let after_stop = statuses(&events);
    let last = after_stop.last().expect("status after stop");
    assert!(
        last.can_continue,
        "after stopping a turn, can_continue must flip true: {last:?}"
    );

    // Rewind back to turn 1: can_continue flips false.
    actor.deliver(Mail::Input(Input::Rewind { to: after_turn_1 }), now(3_500));
    let after_rewind = statuses(&events);
    let last = after_rewind.last().expect("status after rewind");
    assert!(
        !last.can_continue,
        "after rewinding to a completed turn, can_continue must flip false: {last:?}"
    );
}

/// The provider the opening's frame runs at.
const ENDPOINT: &str = "https://example.test/v1";

/// One window of a plan, `used` of it spent, resetting at `reset_ms` where
/// the provider says.
fn window(used: f64, reset_ms: Option<u64>) -> lh_core::limits::Window {
    lh_core::limits::Window {
        label: "5h".into(),
        used,
        reset_ms: reset_ms.map(Wall::from_millis),
    }
}

/// What the daemon heard of a provider's plan.
fn reading(windows: Vec<lh_core::limits::Window>) -> Mail {
    Mail::Limits {
        endpoint: ENDPOINT.into(),
        reading: Box::new(lh_core::limits::Limits { windows }),
    }
}

/// What each runtime a view was told said of the plan, in order.
fn plans(events: &Receiver<Event>) -> Vec<Option<lh_core::limits::Limits>> {
    events
        .try_iter()
        .filter_map(|event| match event {
            Event::Status { runtime, .. } | Event::Head { runtime, .. } => Some(runtime.limits),
            _ => None,
        })
        .collect()
}

#[test]
fn a_reading_says_nothing_new_again_until_it_says_another_thing() {
    let (dir, mut actor) = actor();
    let events = subscribe(&mut actor, 64);
    plans(&events);

    // The first reading is news, and the same one read again is not: no view
    // shows anything it was not already showing.
    actor.deliver(reading(vec![window(0.37, None)]), now(1_000));
    actor.deliver(reading(vec![window(0.37, None)]), now(60_000));
    let told = plans(&events);

    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(
        told[0]
            .as_ref()
            .and_then(|limits| limits.line(Wall::from_millis(1_000_000)))
            .as_deref(),
        Some("5h 37%")
    );

    // Another number is another thing to say.
    actor.deliver(reading(vec![window(0.40, None)]), now(120_000));
    let told = plans(&events);

    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(
        told[0]
            .as_ref()
            .and_then(|limits| limits.line(Wall::from_millis(1_000_000)))
            .as_deref(),
        Some("5h 40%")
    );
    drop(dir);
}

#[test]
fn a_window_with_no_reset_stands_an_hour_and_then_is_not_said() {
    let (_dir, mut actor) = actor();
    let events = subscribe(&mut actor, 64);
    plans(&events);

    // One window that names no reset, and one that does: only the first is the
    // reading's age to end.
    actor.deliver(
        reading(vec![window(0.37, None), window(0.12, Some(u64::MAX))]),
        now(1_000),
    );
    // The actor wakes when the reading ages, and not before.
    assert_eq!(
        actor.deadline(),
        Some(lh_core::Moment::from_millis(
            1_000 + lh_core::limits::AGE_MS
        ))
    );
    plans(&events);

    actor.deliver(
        Mail::Input(Input::Tick),
        now(1_000 + lh_core::limits::AGE_MS),
    );
    let told = plans(&events);

    let last = told.last().expect("a runtime").as_ref().expect("a reading");
    assert_eq!(last.windows, [window(0.12, Some(u64::MAX))]);
    // What is left is the reset's to end, so the reading no longer ages.
    assert_ne!(
        actor.deadline(),
        Some(lh_core::Moment::from_millis(
            1_000 + lh_core::limits::AGE_MS
        ))
    );
}

#[test]
fn a_file_taken_up_again_drops_what_the_last_one_said() {
    let (dir, mut actor) = actor();
    let events = subscribe(&mut actor, 64);
    plans(&events);

    actor.deliver(reading(vec![window(0.37, None)]), now(1_000));
    assert!(plans(&events).last().is_some_and(|plan| plan.is_some()));

    // The file read again with a provider that declares no `limits`: the
    // change a reload sends, and not one thing it said before is this file's
    // to say. The next request reads afresh.
    let change = SettingsChange {
        config: Some(config()),
        ..SettingsChange::default()
    };
    actor.deliver(
        Mail::Input(Input::Settings {
            change: Box::new(change),
        }),
        now(2_000),
    );
    assert!(std::mem::take(&mut actor.workers().asked).contains(&Asked::Adopt));
    assert!(plans(&events).last().is_some_and(|plan| plan.is_none()));

    // Another profile, and the same: what a provider said is not another's.
    actor.deliver(reading(vec![window(0.37, None)]), now(3_000));
    assert!(plans(&events).last().is_some_and(|plan| plan.is_some()));
    let change = SettingsChange {
        profile: Some("other".into()),
        ..SettingsChange::default()
    };
    actor.deliver(
        Mail::Input(Input::Settings {
            change: Box::new(change),
        }),
        now(4_000),
    );
    assert!(plans(&events).last().is_some_and(|plan| plan.is_none()));
    drop(dir);
}
