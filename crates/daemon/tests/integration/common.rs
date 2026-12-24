//! What the tests of the daemon share: a directory, a session's opening,
//! and replies a model could give.

use lh_client::{
    protocol::Loadable,
    record::{Record, VERSION},
};
use lh_core::{
    argv::{Argv, InputMode, Shell},
    conversation::{Assistant, Role},
    error::Result,
    model::ModelResult,
    record::{InputOrigin, Settings},
    time::{Moment, Wall},
    usage::Speed,
};
use lh_daemon::{
    actor::{self, Actor, Handle, Mail, Watcher, Workers},
    log,
    registry::{Host, Post, Registry, Start},
};
use lh_host::file::{Directory, Open};
use lh_session::{
    machine::{Config, Exchange, Input, Job, Now, Request, Sent},
    retry::Budget,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
        mpsc::{Receiver, Sender},
    },
    thread,
    time::Duration,
};

pub const CLIENT: &str = "00000000000000aa";

/// A directory of the test's own, gone with it.
pub struct Dir(pub Directory);

impl Dir {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);

        let name = format!(
            "lh-daemon-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);

        Self(Directory::create(&path).unwrap())
    }

    pub fn log(&self) -> PathBuf {
        self.0.path().join(log::NAME)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0.path());
    }
}

pub fn opening() -> Vec<Record> {
    let records = json!([
        {"type": "session", "version": VERSION, "shells": [{"name": "shell", "launcher": ["sh", "-c"]}],
         "directory": "/", "created_ms": 1},
        {"type": "frame", "endpoint": "https://example.test/v1", "wire": "chat_completions",
         "model": "m", "max_tokens": null, "instructions": "be brief",
         "tools": [{"name": "shell", "parameters": {"properties": {}}}],
         "extra_body": null, "cache_ttl": null},
    ]);

    serde_json::from_value(records).unwrap()
}

/// Writes a root session's log on disk as a started session with a grant,
/// optionally knowing one child it had already been issued an agent call for.
pub fn seed_root(state: &std::path::Path, id: &str, child: Option<(&str, &str)>) -> PathBuf {
    let home = state.join(id);
    lh_host::file::create_dir(&home).unwrap();
    let directory = Directory::open(&home).unwrap();
    let mut log = lh_daemon::log::Log::create(&directory).unwrap();

    let mut records = opening();
    records.push(Record::Settings(Settings {
        name: None,
        profile: "default".into(),
        effort: None,
        shells: None,
        model: None,
        off: BTreeMap::new(),
        agent_descriptions: BTreeMap::new(),
        agent_model: None,
        agent_effort: None,
        agent_max: None,
    }));
    records.push(Record::Grant(Box::new(config().grant)));
    if let Some((name, profile)) = child {
        records.push(Record::Child {
            name: name.into(),
            profile: profile.into(),
            dispatch: None,
        });
    }
    for record in &records {
        log.append(record).unwrap();
    }
    log.sync().unwrap();
    home
}

pub fn grant(auto: bool) -> lh_core::grant::Grant {
    lh_core::grant::Grant::root(
        lh_core::grant::Tree {
            auto,
            running: 4,
            attended: true,
        },
        lh_core::grant::Layer {
            profile: "default".into(),
            agents: ["reviewer".into()].into(),
            ..Default::default()
        },
    )
}

pub fn config() -> Config {
    Config {
        grant: grant(true),
        retry: Budget::default(),
        ..Config::default()
    }
}

pub fn now(ms: u64) -> Now {
    Now {
        at: Moment::from_millis(ms),
        wall: Wall::from_millis(1_700_000_000_000 + ms),
    }
}

pub fn said(message: Assistant) -> Exchange {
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
        reasoning_field: None,
        status: 200,
        retry_after_ms: None,
        resets_ms: None,
        bytes: 0,
        output_ms: None,
        answer_ms: None,
        request_id: None,
        cost_usd_estimate: None,
        cold_usd_estimate: None,
        sent: Sent {
            body_sha256: "0123456789abcdef".into(),
            prefix: None,
            unsent_thinking: 0,
        },
    }
}

pub fn answer(text: &str) -> Exchange {
    said(Assistant::text(text.into()))
}

pub fn prompt(key: u64, text: &str) -> Mail {
    Mail::Input(Input::Prompt {
        own: None,
        attended: false,
        grant: None,
        client: CLIENT.into(),
        key,
        text: text.into(),
        files: Vec::new(),
        origin: InputOrigin::View,
    })
}

/// A host whose sessions are mailboxes the test reads, and whose reports
/// the test writes.
#[derive(Default)]
pub struct Played {
    pub started: Vec<(String, Option<String>)>,
    pub mail: BTreeMap<String, Receiver<Mail>>,
    pub watchers: BTreeMap<String, Watcher>,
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

    /// Every profile has one file, in a mount of its own name.
    fn loadable(&self, profile: &str) -> Result<Vec<Loadable>> {
        Ok(vec![Loadable {
            name: format!("{profile}/notes"),
            about: format!("What {profile} reads."),
        }])
    }
}

/// Workers whose model says what it was told.
pub struct Echo;

impl Workers for Echo {
    fn request(&mut self, id: u64, request: Request, back: Handle) {
        let user = |message: &&Arc<lh_core::conversation::Message>| message.role() == Role::User;
        let last = request.messages.iter().rev().find(user);
        let text = last.and_then(|message| message.content());

        back.send(Input::Replied {
            request: id,
            exchange: Box::new(answer(&format!("heard: {}", text.unwrap_or_default()))),
        });
    }

    fn abort(&mut self, _id: u64) {}
    fn consult(&mut self, _call: String, _program: Argv, _input: Value, _back: Handle) {}
    fn freeze(
        &mut self,
        _: String,
        _: Vec<lh_session::machine::Outside>,
        _: Arc<lh_core::grant::Grant>,
        _: Handle,
    ) {
        unreachable!("no outside input is configured");
    }

    fn run(&mut self, _request: Job, _back: Handle) {}
    fn kill(&mut self, _call: &str) {}
}

/// The one shell of a session that runs its commands on this machine, and
/// where it runs them.
pub fn here() -> (Vec<Shell>, PathBuf) {
    let shell = Shell {
        name: "shell".into(),
        launcher: Argv::read("/bin/sh\n-c").unwrap(),
        cwd: None,
        input: InputMode::Arg,
        env: BTreeMap::new(),
    };

    (vec![shell], "/".into())
}

/// A host of real actors, each on its thread.
pub struct Threads;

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
                    shells: None,
                    model: birth.model.clone(),
                    off: std::collections::BTreeMap::new(),
                    agent_descriptions: std::collections::BTreeMap::new(),
                    agent_model: None,
                    agent_effort: None,
                    agent_max: None,
                }));

                let mut config = config();
                config.grant.own.profile = birth.profile.clone();
                if let Some(parent) = &birth.grant {
                    config.grant = parent.carve(config.grant.own.clone()).unwrap();
                }
                Actor::create(dir, &records, config, Echo, now(0))?
            }
            None => {
                let saved = lh_daemon::log::read(dir)?;
                let state = lh_session::fold::State::replay(&saved)?;
                let mut config = config();
                config.grant = state.grant().unwrap().as_ref().clone();
                Actor::open(dir, config, Echo, now(0))?
            }
        };

        actor.watch(start.watcher, now(0));
        let handle = actor.handle();

        thread::spawn(move || actor.run(mailbox, || now(1)));
        Ok(handle)
    }
}

pub fn daemon(dir: &Dir, budget: usize) -> Sender<Post> {
    let (registry, posts) = Registry::new(dir.0.path().to_owned(), Threads, budget);
    let inbox = registry.inbox();

    thread::spawn(move || registry.run(posts, || Moment::from_millis(0)));
    inbox
}

pub fn heard<T>(receiver: &Receiver<T>) -> T {
    let heard = receiver.recv_timeout(Duration::from_secs(20));
    heard.unwrap_or_else(|_| panic!("an answer in time"))
}
