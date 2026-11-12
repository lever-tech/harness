//! The registry: first with sessions the test plays itself, so every report
//! comes when the test says; then with real actors on their threads.
use lh_core::{
    argv::Argv,
    conversation::Role,
    error::{Error, Result},
    record::{Dispatch, InputOrigin, Settings},
    status::Phase,
    time::Moment,
};
use lh_daemon::{
    actor::{self, Actor, Handle, Mail, Report, Watcher, Workers},
    log,
    registry::{
        Host, PARENT, Post, Registry, SEEN, Start,
        agents::{Ask, Reply},
    },
};
use lh_host::file::Open;
use lh_session::{
    machine::{Input, Request, ToolRequest},
    protocol::{Event, Glance},
    record::{Outcome, Record},
    roster::{Attention, Brief, Ended},
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    sync::{
        Arc,
        mpsc::{Receiver, Sender, channel, sync_channel},
    },
    thread,
    time::Duration,
};

mod common;
use common::*;

fn at(ms: u64) -> Moment {
    Moment::from_millis(ms)
}

/// A reply that lands in a channel.
fn reply() -> (Reply, Receiver<std::result::Result<String, String>>) {
    let (sender, receiver) = channel();
    let reply: Reply = Box::new(move |text| {
        let _ = sender.send(text);
    });

    (reply, receiver)
}

fn send(parent: &str, name: &str, prompt: &str, record: u64, limit: usize, reply: Reply) -> Post {
    let call = format!("call-{record}");

    Post::Agent {
        parent: parent.into(),
        call: call.clone(),
        ask: Ask::Send {
            name: name.into(),
            profile: "reviewer".into(),
            prompt: prompt.into(),
            shell: Argv::try_from(vec!["sh".to_owned(), "-c".to_owned()]).unwrap(),
            dispatch: Dispatch {
                turn: 1,
                tool_call_id: call,
                parent_bytes: record,
            },
            limit,
        },
        reply,
    }
}

fn wait(parent: &str, call: &str, names: &[&str], timeout_s: Option<u32>, reply: Reply) -> Post {
    Post::Agent {
        parent: parent.into(),
        call: call.into(),
        ask: Ask::Wait {
            names: names.iter().map(|name| (*name).into()).collect(),
            timeout_s,
        },
        reply,
    }
}

/// A host whose sessions are mailboxes the test reads, and whose reports
/// the test writes.
#[derive(Default)]
struct Played {
    started: Vec<(String, Option<String>)>,
    mail: BTreeMap<String, Receiver<Mail>>,
    watchers: BTreeMap<String, Watcher>,
}

impl Host for Played {
    fn start(&mut self, start: Start<'_>) -> Result<Handle> {
        match start.birth {
            Some(_) => drop(start.dir.file(log::NAME, Open::New)?),
            None => drop(start.dir.file(log::NAME, Open::Read)?),
        }

        let (handle, mailbox) = actor::mailbox();
        let profile = start.birth.map(|birth| birth.profile.clone());
        let id = start.id.to_owned();

        self.started.push((id.clone(), profile));
        self.mail.insert(id.clone(), mailbox);
        self.watchers.insert(id, start.watcher);

        Ok(handle)
    }
}

/// How a played session stands: idle, and it has taken the mail up to `mark`.
fn idle(mark: u64) -> Report {
    Report {
        glance: Glance {
            profile: "reviewer".into(),
            ..Glance::default()
        },
        phase: None,
        ended: None,
        answer: None,
        views: 0,
        mark,
        gone: false,
        fault: None,
    }
}

fn running(mark: u64) -> Report {
    Report {
        phase: Some(Phase::Thinking),
        ..idle(mark)
    }
}

fn done(mark: u64, seq: u64, answer: &str) -> Report {
    let mut report = idle(mark);
    report.glance.turns = 1;
    report.ended = Some(Ended {
        seq,
        outcome: Outcome::Completed,
        error: None,
    });
    report.answer = Some(Arc::from(answer));
    report
}

struct Stage {
    dir: Dir,
    registry: Registry<Played>,
    posts: Receiver<Post>,
    root: String,
}

impl Stage {
    /// A registry with one session in it, which has said it is idle.
    fn new(budget: usize) -> Self {
        let dir = Dir::new();
        let (registry, posts) = Registry::new(dir.0.path().to_owned(), Played::default(), budget);

        let mut stage = Self {
            dir,
            registry,
            posts,
            root: String::new(),
        };

        let (sender, made) = channel();
        let profile = "default".into();
        stage.post(Post::Create {
            id: None,
            profile,
            reply: sender,
        });

        stage.root = made.recv().unwrap().unwrap();
        stage.says(&stage.root.clone(), idle(0));
        stage
    }

    fn post(&mut self, post: Post) {
        assert!(self.registry.deliver(post, at(0)));
        self.pump(0);
    }

    /// Delivers what the sessions reported.
    fn pump(&mut self, ms: u64) {
        while let Ok(post) = self.posts.try_recv() {
            assert!(self.registry.deliver(post, at(ms)));
        }
    }

    fn child(&self, name: &str) -> String {
        format!("{}/{name}", self.root)
    }

    /// The played session `id` reports.
    fn says(&mut self, id: &str, report: Report) {
        (self.registry.host().watchers[id])(report);
        self.pump(0);
    }

    /// What the session `id` was mailed since the last look.
    fn mailed(&mut self, id: &str) -> Vec<String> {
        let mail = self.registry.host().mail[id].try_iter();

        mail.map(|mail| match mail {
            Mail::Input(Input::Prompt { text, .. }) => format!("prompt {text}"),
            Mail::Input(Input::Stop) => "stop".into(),
            Mail::Input(_) => "input".into(),
            Mail::Subscribe(_) => "subscribe".into(),
            Mail::Read { .. } => "read".into(),
            Mail::Mark(mark) => format!("mark {mark}"),
            Mail::Retire => "retire".into(),
            Mail::Close => "close".into(),
        })
        .collect()
    }

    fn starts(&mut self, id: &str) -> usize {
        let started = &self.registry.host().started;
        started.iter().filter(|(other, _)| other == id).count()
    }
}

#[test]
fn mail_starts_its_session_and_a_view_of_none_is_told() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();

    assert_eq!(
        stage.registry.host().started,
        [(root.clone(), Some("default".into()))]
    );

    let (view, _events) = sync_channel(8);
    stage.post(Post::Mail {
        id: root.clone(),
        mail: Mail::Subscribe(view.into()),
    });
    stage.post(Post::Mail {
        id: root.clone(),
        mail: prompt(1, "hello"),
    });
    assert_eq!(stage.mailed(&root), ["subscribe", "prompt hello", "mark 1"]);

    let (view, events) = sync_channel(8);
    stage.post(Post::Mail {
        id: "nobody".into(),
        mail: Mail::Subscribe(view.into()),
    });

    let Ok(Event::Fault(fault)) = events.try_recv() else {
        panic!("a fault");
    };
    assert!(fault.contains("UnknownSession"), "{fault}");

    // A session by a name of the caller's is made once, then only found.
    for _ in 0..2 {
        let (sender, made) = channel();
        stage.post(Post::Create {
            id: Some("named".into()),
            profile: "default".into(),
            reply: sender,
        });
        assert_eq!(made.recv().unwrap().unwrap(), "named");
    }
    assert_eq!(stage.starts("named"), 1);

    let (sender, made) = channel();
    stage.post(Post::Create {
        id: Some("a/child".into()),
        profile: "default".into(),
        reply: sender,
    });
    assert!(made.recv().unwrap().is_err());
}

#[test]
fn a_send_makes_the_child_and_keys_its_prompt_by_the_parents_record() {
    let mut stage = Stage::new(8);
    let (root, review) = (stage.root.clone(), stage.child("review"));

    let (told, said) = reply();
    stage.post(send(&root, "review", "look", 7, 4, told));

    assert_eq!(
        said.try_recv().unwrap().unwrap(),
        "review (reviewer) is on it; {\"wait\": [\"review\"]} waits for its answer\n"
    );
    assert_eq!(stage.starts(&review), 1);
    assert_eq!(
        stage.registry.host().started[1].1.as_deref(),
        Some("reviewer")
    );

    let mail: Vec<_> = stage.registry.host().mail[&review].try_iter().collect();
    let [
        Mail::Input(Input::Prompt {
            client,
            key,
            origin,
            ..
        }),
        Mail::Mark(1),
    ] = &mail[..]
    else {
        panic!("a prompt and its mark");
    };
    assert_eq!((client.as_str(), *key), (PARENT, 7));
    assert!(matches!(origin, InputOrigin::Parent { dispatch } if dispatch.parent_bytes == 7));

    // Until the child says it is done with that, it takes no other.
    let (told, said) = reply();
    stage.post(send(&root, "review", "and this", 9, 4, told));
    assert_eq!(
        said.try_recv().unwrap().unwrap_err(),
        "review is still on its last message: wait for it, or stop it"
    );

    // Only so many children run at once.
    let (told, said) = reply();
    stage.post(send(&root, "other", "look too", 11, 1, told));
    assert_eq!(
        said.try_recv().unwrap().unwrap_err(),
        "1 child already running, the most this profile allows: wait for one first"
    );
    assert_eq!(stage.starts(&stage.child("other")), 0);
}

#[test]
fn a_wait_is_answered_by_the_report_that_holds_the_send() {
    let mut stage = Stage::new(8);
    let (root, review) = (stage.root.clone(), stage.child("review"));

    let (told, _said) = reply();
    stage.post(send(&root, "review", "look", 7, 4, told));

    let (told, said) = reply();
    stage.post(wait(&root, "w", &["review"], None, told));

    // Written before the prompt was taken: it says nothing about it.
    stage.says(&review, idle(0));
    assert!(said.try_recv().is_err());

    stage.says(&review, running(1));
    assert!(said.try_recv().is_err());

    stage.says(&review, done(1, 6, "it is fine"));
    assert_eq!(
        said.try_recv().unwrap().unwrap(),
        "review (reviewer): done · 1 turn\nit is fine\n"
    );

    // Nothing runs now: a wait reads how they stand.
    let (told, said) = reply();
    stage.post(wait(&root, "w", &["review", "ghost"], None, told));
    assert_eq!(
        said.try_recv().unwrap().unwrap(),
        "review (reviewer): done · 1 turn\nit is fine\n\nghost: not started\n"
    );
}

#[test]
fn a_wait_ends_on_the_first_child_and_says_how_to_wait_for_the_rest() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();

    for (name, record) in [("a", 3), ("b", 5), ("c", 7)] {
        let (told, _said) = reply();
        stage.post(send(&root, name, "look", record, 4, told));
        stage.says(&stage.child(name), running(1));
    }

    let (told, said) = reply();
    stage.post(wait(&root, "w", &["a", "b", "c"], None, told));
    assert!(said.try_recv().is_err());

    stage.says(&stage.child("b"), done(1, 6, "b's answer"));
    assert_eq!(
        said.try_recv().unwrap().unwrap(),
        "b is done; the others still run: {\"wait\": [\"a\", \"c\"]} waits for them\n\n\
         a (reviewer): running · thinking · 0 turns\n\n\
         b (reviewer): done · 1 turn\nb's answer\n\n\
         c (reviewer): running · thinking · 0 turns\n"
    );

    // A wait concerns the children that ran when it began: b's end is old.
    let (told, said) = reply();
    stage.post(wait(&root, "w", &["a", "b"], None, told));
    assert!(said.try_recv().is_err());

    let (told, stopped) = reply();
    stage.post(Post::Agent {
        parent: root.clone(),
        call: "s".into(),
        ask: Ask::Stop { name: "a".into() },
        reply: told,
    });
    assert_eq!(
        stopped.try_recv().unwrap().unwrap(),
        "a is stopping: {\"wait\": [\"a\"]} waits until it has\n"
    );
    assert_eq!(
        stage.mailed(&stage.child("a")),
        ["prompt look", "mark 1", "stop", "mark 2"]
    );

    let mut cut = idle(2);
    cut.glance.turns = 1;
    cut.ended = Some(Ended {
        seq: 9,
        outcome: Outcome::Cancelled,
        error: None,
    });
    stage.says(&stage.child("a"), cut);

    let text = said.try_recv().unwrap().unwrap();
    assert!(
        text.starts_with("a (reviewer): stopped · 1 turn\n\nb (reviewer): done"),
        "{text}"
    );

    let (told, stopped) = reply();
    stage.post(Post::Agent {
        parent: root.clone(),
        call: "s".into(),
        ask: Ask::Stop { name: "a".into() },
        reply: told,
    });
    assert_eq!(
        stopped.try_recv().unwrap().unwrap(),
        "a is idle: nothing to stop\n"
    );
}

#[test]
fn a_wait_ends_when_its_time_is_up_or_its_parent_stops_waiting() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();

    let (told, _said) = reply();
    stage.post(send(&root, "slow", "look", 3, 4, told));
    stage.says(&stage.child("slow"), running(1));

    assert_eq!(stage.registry.deadline(), None);

    let (told, read) = reply();
    stage.post(wait(&root, "r", &["slow"], Some(0), told));
    assert_eq!(
        read.try_recv().unwrap().unwrap(),
        "slow (reviewer): running · thinking · 0 turns\n"
    );

    let (told, timed) = reply();
    stage.post(wait(&root, "t", &["slow"], Some(30), told));
    let (told, killed) = reply();
    stage.post(wait(&root, "k", &["slow"], None, told));

    assert_eq!(stage.registry.deadline(), Some(at(30_000)));

    assert!(stage.registry.deliver(Post::Tick, at(29_999)));
    assert!(timed.try_recv().is_err());

    assert!(stage.registry.deliver(Post::Tick, at(30_000)));
    assert_eq!(
        timed.try_recv().unwrap().unwrap(),
        "slow (reviewer): running · thinking · 0 turns\n"
    );
    assert_eq!(stage.registry.deadline(), None);

    assert!(killed.try_recv().is_err());
    stage.post(Post::Kill {
        parent: root.clone(),
        call: "k".into(),
    });
    assert!(killed.try_recv().unwrap().is_ok());
}

#[test]
fn past_the_budget_the_idle_retire_and_their_mail_waits_for_the_answer() {
    let mut stage = Stage::new(1);
    let (root, review) = (stage.root.clone(), stage.child("review"));

    // Two live, and one of them runs: the idle one is asked to go.
    let (told, _said) = reply();
    stage.post(send(&root, "review", "look", 7, 4, told));
    assert_eq!(stage.mailed(&root), ["retire"]);

    // Mail for it meanwhile waits: it may be read by nobody.
    let (view, _events) = sync_channel(8);
    stage.post(Post::Mail {
        id: root.clone(),
        mail: Mail::Subscribe(view.into()),
    });
    stage.post(Post::Mail {
        id: root.clone(),
        mail: prompt(1, "hello"),
    });
    assert_eq!(stage.mailed(&root), [""; 0]);

    // It went: what waited starts it again, from its log.
    let mut gone = idle(0);
    gone.gone = true;
    stage.says(&root, gone);

    assert_eq!(stage.starts(&root), 2);
    assert_eq!(stage.registry.host().started[2], (root.clone(), None));
    assert_eq!(stage.mailed(&root), ["subscribe", "prompt hello", "mark 1"]);

    // Both run now: nobody is asked.
    stage.says(&root, running(1));
    stage.says(&review, running(1));
    assert_eq!(stage.mailed(&review), ["prompt look", "mark 1"]);

    // The child is done. It is asked, and says no: somebody views it.
    stage.says(&review, done(1, 6, "fine"));
    assert_eq!(stage.mailed(&review), ["retire"]);

    let (view, _events) = sync_channel(8);
    stage.post(Post::Mail {
        id: review.clone(),
        mail: Mail::Subscribe(view.into()),
    });

    let mut viewed = done(1, 6, "fine");
    viewed.views = 1;
    stage.says(&review, viewed);

    // It got what waited, and is not asked again and again.
    assert_eq!(stage.mailed(&review), ["subscribe", "mark 1"]);
    assert_eq!(stage.starts(&review), 1);
}

#[test]
fn a_brief_goes_to_the_lists_when_it_changes_and_seen_is_kept_on_disk() {
    let mut stage = Stage::new(8);
    let root = stage.root.clone();

    let (list, briefs) = sync_channel::<Vec<Brief>>(8);
    stage.post(Post::Watch(list.into()));

    let all = briefs.try_recv().unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(
        (all[0].id.as_str(), all[0].attention()),
        (root.as_str(), Attention::Idle)
    );

    stage.says(&root, running(0));
    assert_eq!(
        briefs.try_recv().unwrap()[0].attention(),
        Attention::Running
    );

    // The same again is no news.
    stage.says(&root, running(0));
    assert!(briefs.try_recv().is_err());

    stage.says(&root, done(0, 6, "fine"));
    assert_eq!(briefs.try_recv().unwrap()[0].attention(), Attention::Unseen);

    stage.post(Post::Seen {
        id: root.clone(),
        seq: 6,
    });
    let brief = briefs.try_recv().unwrap().remove(0);
    assert_eq!((brief.seen, brief.attention()), (Some(6), Attention::Idle));

    let mark = stage.dir.0.path().join(&root).join(SEEN);
    assert_eq!(fs::read_to_string(mark).unwrap(), "6\n");

    // Another daemon reads the mark with the session.
    let path = stage.dir.0.path().to_owned();
    let (mut registry, _posts) = Registry::new(path, Played::default(), 8);

    let report = Box::new(done(0, 6, "fine"));
    registry.deliver(
        Post::Report {
            id: root.clone(),
            life: 0,
            report,
        },
        at(0),
    );

    let (list, briefs) = sync_channel::<Vec<Brief>>(8);
    registry.deliver(Post::Watch(list.into()), at(0));
    assert_eq!(briefs.try_recv().unwrap()[0].seen, Some(6));
}

/// Workers whose model says what it was told.
struct Echo;

impl Workers for Echo {
    fn request(&mut self, id: u64, request: Request, back: Handle) {
        let user = |message: &&Arc<lh_core::conversation::Message>| message.role == Role::User;
        let last = request.messages.iter().rev().find(user);
        let text = last.and_then(|message| message.content.clone());

        back.send(Input::Replied {
            request: id,
            exchange: Box::new(answer(&format!("heard: {}", text.unwrap_or_default()))),
        });
    }

    fn abort(&mut self, _id: u64) {}
    fn consult(&mut self, _call: String, _program: Argv, _input: Value, _back: Handle) {}
    fn run(&mut self, _request: ToolRequest, _back: Handle) {}
    fn kill(&mut self, _call: &str) {}
}

/// A host of real actors, each on its thread.
struct Threads;

impl Host for Threads {
    fn start(&mut self, start: Start<'_>) -> Result<Handle> {
        let dir = start.dir;

        let (mut actor, mailbox) = match start.birth {
            Some(birth) => {
                let mut records = opening();
                records.push(Record::Settings(Settings {
                    name: None,
                    profile: birth.profile.clone(),
                    effort: None,
                    shell: None,
                }));

                Actor::create(dir, &records, config(), Echo)?
            }
            None => Actor::open(dir, config(), Echo, now(0))?,
        };

        actor.watch(start.watcher, now(0));
        let handle = actor.handle();

        thread::spawn(move || actor.run(mailbox, || now(1)));
        Ok(handle)
    }
}

fn daemon(dir: &Dir, budget: usize) -> Sender<Post> {
    let (registry, posts) = Registry::new(dir.0.path().to_owned(), Threads, budget);
    let inbox = registry.inbox();

    thread::spawn(move || registry.run(posts, || at(0)));
    inbox
}

fn heard<T>(receiver: &Receiver<T>) -> T {
    let heard = receiver.recv_timeout(Duration::from_secs(20));
    heard.unwrap_or_else(|_| panic!("an answer in time"))
}

#[test]
fn a_parent_sends_and_waits_while_every_idle_session_retires() {
    let dir = Dir::new();

    // No budget at all: whatever is idle and unviewed goes, and comes back
    // for its next mail.
    let inbox = daemon(&dir, 0);

    let (sender, made) = channel();
    let profile = "default".into();
    inbox
        .send(Post::Create {
            id: None,
            profile,
            reply: sender,
        })
        .ok()
        .unwrap();
    let root = heard(&made).unwrap();

    let (told, said) = reply();
    inbox
        .send(send(&root, "review", "look", 7, 4, told))
        .ok()
        .unwrap();
    assert!(
        heard(&said)
            .unwrap()
            .starts_with("review (reviewer) is on it")
    );

    let (told, said) = reply();
    inbox
        .send(wait(&root, "w", &["review"], None, told))
        .ok()
        .unwrap();
    assert_eq!(
        heard(&said).unwrap(),
        "review (reviewer): done · 1 turn\nheard: look\n"
    );

    // The same send again, as after a crash of the parent: taken once.
    let (told, said) = reply();
    inbox
        .send(send(&root, "review", "look", 7, 4, told))
        .ok()
        .unwrap();
    assert!(heard(&said).is_ok());

    let (told, said) = reply();
    inbox
        .send(wait(&root, "w", &["review"], None, told))
        .ok()
        .unwrap();
    assert_eq!(
        heard(&said).unwrap(),
        "review (reviewer): done · 1 turn\nheard: look\n"
    );

    // The next message is a second turn of the same child.
    let (told, said) = reply();
    inbox
        .send(send(&root, "review", "again", 12, 4, told))
        .ok()
        .unwrap();
    assert!(heard(&said).is_ok());

    let (told, said) = reply();
    inbox
        .send(wait(&root, "w", &["review"], None, told))
        .ok()
        .unwrap();
    assert_eq!(
        heard(&said).unwrap(),
        "review (reviewer): done · 2 turns\nheard: again\n"
    );

    inbox.send(Post::Close).ok().unwrap();

    // Another daemon knows the child from its log alone.
    let inbox = daemon(&dir, 0);

    let (told, said) = reply();
    inbox
        .send(wait(&root, "w", &["review"], Some(0), told))
        .ok()
        .unwrap();
    assert_eq!(
        heard(&said).unwrap(),
        "review (reviewer): done · 2 turns\nheard: again\n"
    );

    inbox.send(Post::Close).ok().unwrap();
}

#[test]
fn a_start_that_fails_is_the_sends_answer() {
    struct Broken;

    impl Host for Broken {
        fn start(&mut self, _: Start<'_>) -> Result<Handle> {
            Err(Error::new("SessionBusy"))
        }
    }

    let dir = Dir::new();
    fs::create_dir(dir.0.path().join("root")).unwrap();

    let (mut registry, _posts) = Registry::new(dir.0.path().to_owned(), Broken, 8);

    let (told, said) = reply();
    registry.deliver(send("root", "review", "look", 7, 4, told), at(0));

    let error = said.try_recv().unwrap().unwrap_err();
    assert!(
        error.starts_with("review could not start: SessionBusy"),
        "{error}"
    );
}
