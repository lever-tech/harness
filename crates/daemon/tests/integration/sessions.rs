//! Real configured actors and asynchronous child calls through the registry.
use lh_core::record::InputOrigin;
use lh_daemon::{
    actor::Mail,
    registry::{Post, Registry, scan},
    sessions::{Host, LIVE_BUDGET, Options},
};
use lh_host::clock::Clock;
use lh_session::machine::settings::SettingsChange;
use lh_session::{
    machine::Input,
    protocol::{Down, Event, Glance},
    record::{Outcome, Record},
    roster::{Attention, Brief},
};
use lh_testkit::{
    Captured, Peer, body, chat, default_shell, events, merge_profile, profile, response, sh,
    shell_entry, tempdir, tool_call, tool_result, write,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, Sender},
    thread::JoinHandle,
};

fn prof(model: &str, endpoint: &str, extra: Value) -> Value {
    let mut p = profile(model, endpoint);
    merge_profile(&mut p, extra);
    p
}

/// The parent's profile: the default shell and `agents`.
fn lead(model: &str, url: &str, agents: Value) -> Value {
    prof(
        model,
        url,
        json!({"shells": default_shell(sh()), "agents": agents}),
    )
}

/// A registry under `root` whose config holds `profiles`.
fn configured(root: &Path, profiles: Value) -> Running {
    let config = root.join("config.json");
    write(&config, json!({ "profiles": profiles }));

    Running::new(root, &config)
}

struct Running {
    inbox: Sender<Post>,
    thread: Option<JoinHandle<()>>,
}

impl Running {
    /// Starts an isolated registry with the real host and an injected clock.
    fn new(root: &Path, config: &Path) -> Self {
        let clock = Clock::test(None);
        let host = Host::new(config, clock.clone()).with_root(
            "parent".into(),
            Options {
                auto: true,
                attended: false,
                ..Options::default()
            },
        );
        let (registry, mailbox) = Registry::new(root.into(), host, LIVE_BUDGET);
        let inbox = registry.inbox();
        let thread = std::thread::spawn(move || registry.run(mailbox, || clock.moment()));
        Self {
            inbox,
            thread: Some(thread),
        }
    }

    /// Creates a watched parent before mailing its first prompt.
    fn prompt(&self) -> Receiver<Event> {
        let events = self.begin(Vec::new(), None);
        self.mail(Mail::Input(Input::Prompt {
            own: None,
            attended: false,
            grant: None,
            client: "0123456789abcdef".into(),
            key: 1,
            text: "delegate".into(),
            files: Vec::new(),
            origin: InputOrigin::View,
        }));
        events
    }

    /// Creates the root `id` as a client asked, attended when a person is
    /// at that client, and follows it.
    fn root(&self, id: &str, attended: bool) -> Receiver<Event> {
        let (reply, made) = mpsc::channel();
        self.inbox
            .send(Post::Create {
                tree: Some((false, attended)),
                directory: None,
                id: Some(id.into()),
                profile: "parent".into(),
                shells: Vec::new(),
                reply: reply.into(),
                model: None,
                archived: false,
            })
            .unwrap();
        assert_eq!(made.recv_timeout(lh_testkit::HANG).unwrap().unwrap(), id);

        let (view, events) = mpsc::sync_channel(256);
        self.inbox
            .send(Post::Mail {
                id: id.into(),
                mail: Mail::Subscribe {
                    after: None,
                    view: view.into(),
                },
            })
            .unwrap();
        events
    }

    /// Says `text` to the session `id`, as a client nobody is at does.
    fn say(&self, id: &str, key: u64, text: &str) {
        let (sender, taken) = mpsc::channel();
        self.inbox
            .send(Post::Mail {
                id: id.into(),
                mail: Mail::Submit {
                    input: Input::Prompt {
                        own: None,
                        attended: false,
                        grant: None,
                        client: "0123456789abcdef".into(),
                        key,
                        text: text.into(),
                        files: Vec::new(),
                        origin: InputOrigin::View,
                    },
                    load: Vec::new(),
                    attached: Vec::new(),
                    taken: sender.into(),
                    uploads: Vec::new(),
                    mark: 0,
                },
            })
            .unwrap();
        taken.recv_timeout(lh_testkit::HANG).unwrap().unwrap();
    }

    /// Follows the list: what the owner says of each session as it changes.
    fn follow(&self) -> Receiver<Down> {
        let (sender, list) = mpsc::channel();
        self.inbox.send(Post::Watch(sender.into())).unwrap();

        list
    }

    /// What the owner says of every session now.
    fn listed(&self) -> Vec<Brief> {
        match self.follow().recv_timeout(lh_testkit::HANG).unwrap() {
            Down::Briefs { briefs } => briefs,
            other => panic!("briefs, not {other:?}"),
        }
    }

    /// Follows the session `id` as a client does, without making it.
    fn events(&self, id: &str) -> Receiver<Event> {
        let (view, events) = mpsc::sync_channel(256);
        self.inbox
            .send(Post::Mail {
                id: id.into(),
                mail: Mail::Subscribe {
                    after: None,
                    view: view.into(),
                },
            })
            .unwrap();

        events
    }

    /// Starts the parent as `Up::Create` asks, without prompting it.
    fn begin(
        &self,
        shells: Vec<(Option<String>, String)>,
        directory: Option<PathBuf>,
    ) -> Receiver<Event> {
        let (reply, made) = mpsc::channel();
        self.inbox
            .send(Post::Create {
                tree: None,
                directory,
                id: Some("parent".into()),
                profile: "parent".into(),
                shells,
                reply: reply.into(),
                model: None,
                archived: false,
            })
            .unwrap();
        assert_eq!(
            made.recv_timeout(lh_testkit::HANG).unwrap().unwrap(),
            "parent"
        );
        let (view, events) = mpsc::sync_channel(256);
        self.mail(Mail::Subscribe {
            after: None,
            view: view.into(),
        });

        events
    }

    /// Takes one change of the parent's settings, and says what came of it.
    fn change(&self, _key: u64, change: SettingsChange) -> lh_daemon::actor::Taken {
        let (sender, taken) = mpsc::channel();
        let input = Input::Settings {
            change: Box::new(change),
        };
        self.mail(Mail::Submit {
            input,
            load: Vec::new(),
            attached: Vec::new(),
            taken: sender.into(),
            uploads: Vec::new(),
            mark: 0,
        });

        taken.recv_timeout(lh_testkit::HANG).unwrap()
    }

    /// Routes every parent input through the registry's mark fence.
    fn mail(&self, mail: Mail) {
        self.inbox
            .send(Post::Mail {
                id: "parent".into(),
                mail,
            })
            .unwrap();
    }
}

impl Drop for Running {
    /// Closes the registry before its host joins the session threads.
    fn drop(&mut self) {
        let _ = self.inbox.send(Post::Close);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

/// A reply calling `tool` with `arguments` once.
fn reply(id: &str, tool: &str, arguments: Value) -> Vec<u8> {
    response(&chat(Some(json!([tool_call(0, id, tool, arguments)]))))
}

/// Encodes one agent call without replacing the actual provider decoder.
fn agent(id: &str, arguments: Value) -> Vec<u8> {
    reply(id, "agent", arguments)
}

/// A provider's stream answering `text`.
fn says(text: &str) -> Vec<u8> {
    let delta = json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}]});

    response(&(events(&[delta]) + "data: [DONE]\n\n"))
}

/// An answer past what a tool shows uncut: `{tag}_START`, `{tag}_MIDDLE`
/// and `{tag}_END` among 800 lines of multi-byte text.
fn big(tag: &str) -> String {
    let digits = "0123456789abcdef".repeat(2);
    let line = |i: usize| format!("café 🚀 line {i:04}: résumé naïve über {digits}\n");
    let half = |range: std::ops::Range<usize>| range.map(line).collect::<String>();
    let big = format!(
        "{tag}_START\n{}{tag}_MIDDLE\n{}{tag}_END\n",
        half(0..400),
        half(400..800)
    );
    assert!(big.len() > lh_core::argv::SHELL_OUTPUT_BYTES as usize);

    big
}

/// The message call `id` was answered with in a log's `records`.
fn logged<'a>(records: &'a [Value], id: &str) -> &'a Value {
    let found = records
        .iter()
        .find(|record| record["message"]["tool_call_id"] == id);

    &found.unwrap_or_else(|| panic!("no result for {id}"))["message"]
}

/// How the parent's turn ended, each record passed to `seen` on the way.
fn finished(events: &Receiver<Event>, mut seen: impl FnMut(&Record)) -> Outcome {
    loop {
        match events
            .recv_timeout(lh_testkit::HANG)
            .expect("session did not finish")
        {
            Event::Record { record, .. } => {
                if let Record::Done(done) = record.as_ref() {
                    return done.outcome;
                }
                seen(&record);
            }
            Event::Fault(error) => panic!("{error}"),
            _ => {}
        }
    }
}

fn wait_completed(events: &Receiver<Event>) {
    assert_eq!(finished(events, |_| {}), Outcome::Completed);
}

/// Puts the session `id` away, or brings it back, as a person does, and says
/// what came of it.
fn archive_as(running: &Running, id: &str, back: bool) -> lh_core::error::Result<()> {
    let (reply, done) = mpsc::channel();
    running
        .inbox
        .send(Post::Archive {
            id: id.into(),
            back,
            reply: reply.into(),
        })
        .unwrap();

    done.recv_timeout(lh_testkit::HANG).unwrap()
}

/// A turn is over before a client can see that it is: a person who puts the
/// session away the moment its `Done` record arrives is never refused for a
/// session that still runs there. Each turn is its own, and the loop is
/// bounded.
#[test]
fn an_archive_asked_on_the_done_record_finds_the_session_at_rest() {
    const TURNS: u64 = 12;

    let root = tempdir();
    let answers: Vec<Vec<u8>> = (0..TURNS).map(|_| says("heard")).collect();
    let parent = Peer::start(answers);
    let running = configured(
        root.path(),
        json!({"parent": lead("m", &parent.url, json!([]))}),
    );
    let mut events = running.begin(Vec::new(), None);

    for turn in 1..=TURNS {
        running.say("parent", turn, "again");
        assert_eq!(finished(&events, |_| {}), Outcome::Completed, "turn {turn}");

        // The record is the client's news. The registry's is older: the list
        // says the session is at rest, and the put-away is taken.
        let brief = running
            .listed()
            .into_iter()
            .find(|brief| brief.id == "parent");
        assert!(
            brief.is_some_and(|brief| brief.phase.is_none()),
            "turn {turn}: the registry still says the session runs"
        );
        assert_eq!(archive_as(&running, "parent", false), Ok(()), "turn {turn}");
        assert_eq!(archive_as(&running, "parent", true), Ok(()), "turn {turn}");

        events = running.events("parent");
    }
}

/// A parent under `root` that sends `review`, which answers `answer`,
/// waits on it as `wait` says, then runs `command` on `load`: the
/// parent's last request, and its log.
fn delegate(
    root: &Path,
    answer: &str,
    wait: Value,
    command: &str,
    read: &str,
) -> (Captured, Vec<Value>) {
    let parent = Peer::start(vec![
        agent(
            "send",
            json!({"action": "send", "name":"review","profile":"reviewer","prompt":"review it"}),
        ),
        agent("wait", wait),
        reply("loaded", "shell", json!({"command":command,"read":read})),
        response(&chat(None)),
    ]);
    let child = Peer::start(vec![says(answer)]);
    let running = configured(
        root,
        json!({
            "parent": lead("parent-model", &parent.url, json!(["reviewer"])),
            "reviewer": prof("child-model", &child.url, json!({
                "shells": [shell_entry("box", sh())],
            })),
        }),
    );
    wait_completed(&running.prompt());
    drop(running);

    let requests = parent.finish();
    assert_eq!(requests.len(), 4);
    assert_eq!(child.finish().len(), 1);

    let log = lh_testkit::records(&root.join("parent/log.jsonl"));
    (requests.into_iter().last().unwrap(), log)
}

/// The peer a parent on its first request sends `review` to, waits on, and
/// answers over: the send, the child's one answer, the wait, the reply.
fn child_peer() -> Peer {
    Peer::start(vec![
        agent(
            "send",
            json!({"action": "send", "name":"review","profile":"reviewer","prompt":"review it"}),
        ),
        says("looked"),
        agent("wait", json!({"action": "wait", "names": ["review"]})),
        response(&chat(None)),
    ])
}

/// The body of the child's one request, when a parent started on `model`
/// (none: its profile's own) sends `review` through its entry over the file
/// `config` writes for `url`.
///
/// One endpoint serves all of it, in request order: the parent's send, the
/// child's one request, then the parent's wait and final reply. The wait
/// cannot answer before the child does, so the child's request is second.
fn child_request(
    root: &Path,
    model: Option<&str>,
    peer: Peer,
    config: impl FnOnce(&str) -> Value,
) -> Value {
    let path = root.join("config.json");
    write(&path, config(&peer.url));
    let options = Options {
        model: model.map(str::to_owned),
        auto: true,
        ..Options::default()
    };
    let running = Running::with_options(root, &path, options);
    wait_completed(&running.prompt());
    drop(running);

    // Only the child's request carries the prompt as a user message: the
    // parent's own prompt is `delegate`, and its send is a tool call.
    let sent: Vec<Value> = peer.finish().iter().map(body).collect();
    let from_child: Vec<Value> = (sent.iter())
        .filter(|body| {
            (body["messages"].as_array().unwrap().iter())
                .any(|m| m["role"] == "user" && m["content"] == "review it")
        })
        .cloned()
        .collect();
    assert_eq!(from_child.len(), 1, "the child made one request");
    from_child.into_iter().next().unwrap()
}

/// The child's request body when a parent started on `model` sends `review`
/// through `entry` to a `reviewer` profile that names no model.
fn child_body(root: &Path, model: &str, entry: Value) -> Value {
    let peer = child_peer();
    child_request(root, Some(model), peer, |url| {
        json!({
            "models": {
                "override": {"id": "override-model", "provider": {"endpoint": url}},
                "other": {"id": "other-model", "provider": {"endpoint": url}},
            },
            "profiles": {
                "parent": lead("parent-model", url, json!([entry])),
                "reviewer": {"shells": default_shell(sh())},
            },
        })
    })
}

/// A child whose profile names no model runs on the model its parent runs
/// on: the parent's own choice, here `override`, is its record's id.
#[test]
fn a_child_with_no_model_runs_on_its_parents_model() {
    let root = tempdir();
    let sent = child_body(
        root.path(),
        "override",
        json!({"profile": "reviewer", "name": "review"}),
    );

    assert_eq!(sent["model"], "override-model");
}

/// An `agents` entry naming `other` makes its child run on `other`'s id,
/// whatever the parent runs on.
#[test]
fn an_agents_entry_model_is_the_model_its_child_runs_on() {
    let root = tempdir();
    let sent = child_body(
        root.path(),
        "override",
        json!({"profile": "reviewer", "name": "review", "model": "other"}),
    );

    assert_eq!(sent["model"], "other-model");
}

/// An `agents` entry naming an effort makes its child think at it, ahead of
/// the child's own profile `effort`.
#[test]
fn an_agents_entry_effort_is_the_effort_its_child_runs_at() {
    let root = tempdir();
    let peer = child_peer();
    let sent = child_request(root.path(), Some("override"), peer, |url| {
        json!({
            "models": {
                "override": {"id": "override-model", "provider": {"endpoint": url}},
            },
            "profiles": {
                "parent": lead(
                    "parent-model",
                    url,
                    json!([{"profile": "reviewer", "name": "review", "effort": "high"}]),
                ),
                "reviewer": {"shells": default_shell(sh()), "effort": "low"},
            },
        })
    });

    assert_eq!(sent["reasoning_effort"], "high");
}

/// An effort an `agents` entry prefers that the child's model does not offer
/// is skipped for the next one the model does.
#[test]
fn an_entry_effort_skips_the_one_its_model_does_not_offer() {
    let root = tempdir();
    let peer = child_peer();
    let sent = child_request(root.path(), Some("override"), peer, |url| {
        json!({
            "models": {
                "override": {"id": "override-model", "provider": {"endpoint": url}},
                "other": {
                    "id": "other-model",
                    "provider": {"endpoint": url},
                    "efforts": ["low", "medium"],
                    "default_effort": "low",
                },
            },
            "profiles": {
                "parent": lead(
                    "parent-model",
                    url,
                    json!([{
                        "profile": "reviewer",
                        "name": "review",
                        "model": "other",
                        "effort": ["max", "medium"],
                    }]),
                ),
                "reviewer": {"shells": default_shell(sh())},
            },
        })
    });

    assert_eq!(sent["model"], "other-model");
    assert_eq!(sent["reasoning_effort"], "medium");
}

/// An `agents` entry whose efforts the child's model offers none of leaves
/// the child at the effort its model carries: the child's profile names none.
#[test]
fn an_entry_effort_its_model_offers_none_of_leaves_the_models_default() {
    let root = tempdir();
    let peer = child_peer();
    let sent = child_request(root.path(), Some("override"), peer, |url| {
        json!({
            "models": {
                "override": {"id": "override-model", "provider": {"endpoint": url}},
                "other": {
                    "id": "other-model",
                    "provider": {"endpoint": url},
                    "efforts": ["low", "medium"],
                    "default_effort": "low",
                },
            },
            "profiles": {
                "parent": lead(
                    "parent-model",
                    url,
                    json!([{
                        "profile": "reviewer",
                        "name": "review",
                        "model": "other",
                        "effort": "max",
                    }]),
                ),
                "reviewer": {"shells": default_shell(sh())},
            },
        })
    });

    assert_eq!(sent["reasoning_effort"], "low");
}

/// A config with an `override` model and the `parent` profile on `model`,
/// both answered by `url`. Every profile in `extra` is listed too.
fn keeps_config(root: &Path, url: &str, extra: Value) -> PathBuf {
    let config = root.join("config.json");
    let mut profiles = json!({"parent": lead("base-model", url, json!([]))});
    merge_profile(&mut profiles, extra);
    write(
        &config,
        json!({
            "models": {
                "override": {"id": "override-model", "provider": {"endpoint": url}},
                "base": {"id": "base-model", "provider": {"endpoint": url}},
            },
            "profiles": profiles,
        }),
    );
    config
}

/// A root started on `override` keeps it when the session reopens, with no
/// model named by the client: the next request still goes to `override`.
#[test]
fn a_root_keeps_its_chosen_model_across_a_reopen() {
    let root = tempdir();
    let peer = Peer::start(vec![says("one"), says("two")]);
    let config = keeps_config(root.path(), &peer.url, json!({}));

    let options = Options {
        model: Some("override".into()),
        auto: true,
        ..Options::default()
    };
    let running = Running::with_options(root.path(), &config, options);
    let events = running.begin(Vec::new(), None);
    assert_eq!(running.submit_prompt(1, "first"), Ok(()));
    wait_completed(&events);
    drop(running);

    let reopened = Running::new(root.path(), &config);
    let events = reopened.begin(Vec::new(), None);
    assert_eq!(reopened.submit_prompt(2, "second"), Ok(()));
    wait_completed(&events);
    drop(reopened);

    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(body(&requests[0])["model"], "override-model");
    assert_eq!(body(&requests[1])["model"], "override-model");
}

/// A child born on its parent's model keeps it when the child reopens: the
/// reopen has no birth, so the model comes from the child's record.
#[test]
fn a_child_keeps_its_birth_model_across_a_reopen() {
    let root = tempdir();
    let peer = Peer::start(vec![
        agent(
            "send",
            json!({"action": "send", "name":"review","profile":"reviewer","prompt":"review it"}),
        ),
        says("looked"),
        agent("wait", json!({"action": "wait", "names": ["review"]})),
        response(&chat(None)),
        says("again"),
    ]);
    let config = root.path().join("config.json");
    write(
        &config,
        json!({
            "models": {
                "override": {"id": "override-model", "provider": {"endpoint": &peer.url}},
            },
            "profiles": {
                "parent": lead("base-model", &peer.url, json!([{"profile": "reviewer", "name": "review"}])),
                "reviewer": {"shells": default_shell(sh())},
            },
        }),
    );
    let options = Options {
        model: Some("override".into()),
        auto: true,
        ..Options::default()
    };
    let running = Running::with_options(root.path(), &config, options);
    wait_completed(&running.prompt());
    drop(running);

    // Reopen the child by its own id, as its parent would mail it. No birth.
    let reopened = Running::new(root.path(), &config);
    let events = reopened.events("parent/review");
    reopened.say("parent/review", 9, "again");
    wait_completed(&events);
    drop(reopened);

    // The child's requests carry its own user messages: the first its
    // parent sent, the second the reopen's.
    let requests = peer.finish();
    let child: Vec<Value> = (requests.iter().map(body))
        .filter(|body| {
            (body["messages"].as_array().unwrap().iter()).any(|m| {
                m["role"] == "user" && (m["content"] == "review it" || m["content"] == "again")
            })
        })
        .collect();
    assert_eq!(
        child.len(),
        2,
        "the child made its request and its reopen's"
    );
    for request in &child {
        assert_eq!(request["model"], "override-model");
    }
}

/// A profile switch keeps the model the person chose, so the next request
/// still goes to it, on the model's own record.
#[test]
fn a_profile_switch_keeps_the_chosen_model() {
    let root = tempdir();
    let peer = Peer::start(vec![says("one"), says("two"), says("three")]);
    let config = keeps_config(
        root.path(),
        &peer.url,
        json!({"other": prof("base-model", &peer.url, json!({}))}),
    );

    let options = Options {
        model: Some("override".into()),
        auto: true,
        ..Options::default()
    };
    let running = Running::with_options(root.path(), &config, options);
    let events = running.begin(Vec::new(), None);
    assert_eq!(running.submit_prompt(1, "first"), Ok(()));
    wait_completed(&events);

    let switch = SettingsChange {
        profile: Some("other".into()),
        ..SettingsChange::default()
    };
    assert_eq!(running.change(2, switch), Ok(()));
    assert_eq!(running.submit_prompt(3, "second"), Ok(()));
    wait_completed(&events);
    drop(running);

    // The switch wrote a Settings record; a reopen reads the model back from it.
    let reopened = Running::new(root.path(), &config);
    let events = reopened.begin(Vec::new(), None);
    assert_eq!(reopened.submit_prompt(4, "third"), Ok(()));
    wait_completed(&events);
    drop(reopened);

    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    assert_eq!(body(&requests[1])["model"], "override-model");
    assert_eq!(body(&requests[2])["model"], "override-model");
}

/// An empty model name resets the session to its profile's own model.
#[test]
fn an_empty_model_resets_a_session_to_its_profile() {
    let root = tempdir();
    let peer = Peer::start(vec![says("one"), says("two")]);
    let config = keeps_config(root.path(), &peer.url, json!({}));

    let options = Options {
        model: Some("override".into()),
        auto: true,
        ..Options::default()
    };
    let running = Running::with_options(root.path(), &config, options);
    let events = running.begin(Vec::new(), None);
    assert_eq!(running.submit_prompt(1, "first"), Ok(()));
    wait_completed(&events);

    let reset = SettingsChange {
        model: Some(String::new()),
        ..SettingsChange::default()
    };
    assert_eq!(running.change(2, reset), Ok(()));
    assert_eq!(running.submit_prompt(3, "second"), Ok(()));
    wait_completed(&events);
    drop(running);

    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(body(&requests[0])["model"], "override-model");
    assert_eq!(body(&requests[1])["model"], "base-model");
}

/// The text of the object `value` names in the parent's `objects/`.
fn object(root: &Path, value: &Value) -> String {
    let value: lh_core::value::Ref = serde_json::from_value(value.clone()).unwrap();
    let objects = lh_host::objects::Objects::open(&root.join("parent")).unwrap();
    objects.verify(&value).unwrap();

    fs::read_to_string(objects.path(&value.id)).unwrap()
}

/// The parent sends, waits without a worker thread, and receives the child's answer as context.
#[test]
fn send_and_wait_put_child_answer_in_parent_context() {
    let root = tempdir();
    let wait = json!({"action": "wait", "names": ["review"],"store":"answer"});
    let (last, parent_records) = delegate(root.path(), "child answer", wait, "cat", "answer");

    let wait_content = tool_result(&last, "wait");
    assert!(wait_content.starts_with("review (reviewer): done · 1 turn\n"));
    assert!(wait_content.contains("stored as \"answer\": 12 bytes, 0 lines"));
    assert!(!wait_content.contains("child answer"));
    assert!(tool_result(&last, "loaded").contains("child answer"));

    let child_records = lh_testkit::records(&root.path().join("parent/agents/review/log.jsonl"));

    // An agent's shells are its own profile's, their lines run where its
    // parent's were.
    let directory = parent_records[0]["directory"].clone();
    let through = json!(["env", "-C", directory, "/bin/sh", "-c"]);
    let shell = |name: &str| json!([{"name": name, "launcher": through, "cwd": directory}]);

    assert_eq!(parent_records[0]["shells"], shell("shell"));
    assert_eq!(child_records[0]["shells"], shell("box"));
    assert_eq!(child_records[0]["directory"], directory);

    let grant = |records: &[Value]| {
        let found = records.iter().find(|record| record["type"] == "grant");
        found.unwrap().clone()
    };
    let (parent_grant, child_grant) = (grant(&parent_records), grant(&child_records));
    assert_eq!(child_grant["layers"].as_array().unwrap().len(), 2);
    assert_eq!(child_grant["tree"], parent_grant["tree"]);
    assert_eq!(child_grant["tree"]["auto"], true);

    let wait = &logged(&parent_records, "wait")["result"];
    assert_eq!(wait["bound"], "answer");
    assert!(logged(&parent_records, "send")["result"]["value"].is_null());
    assert_eq!(
        logged(&parent_records, "loaded")["result"]["value"],
        wait["value"]
    );
    assert_eq!(object(root.path(), &wait["value"]), "child answer");
    assert!(!root.path().join("parent/tool-1.bin").exists());
}

/// Stop cancels an asynchronous wait while the child is still waiting for its provider.
#[test]
fn stop_parent_releases_agent_wait_without_waiting_for_child() {
    let root = tempdir();
    let parent = Peer::start(vec![
        agent(
            "send",
            json!({"action": "send", "name":"review","profile":"reviewer","prompt":"review"}),
        ),
        agent("wait", json!({"action": "wait", "names": ["review"]})),
    ]);
    let (started, connected) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let child = Peer::serve(1, move |_, _| {
        started.send(()).unwrap();
        held.recv_timeout(lh_testkit::HANG).unwrap();
    });
    let running = configured(
        root.path(),
        json!({
            "parent": lead("m", &parent.url, json!(["reviewer"])),
            "reviewer": profile("m", &child.url),
        }),
    );
    let events = running.prompt();
    connected.recv_timeout(lh_testkit::HANG).unwrap();
    let mut stopped = false;
    let outcome = finished(&events, |record| {
        if let Record::Message { message, .. } = record
            && message.tool_calls.iter().any(|call| call.id == "wait")
        {
            running.mail(Mail::Input(Input::Stop));
            stopped = true;
        }
    });
    assert!(stopped);
    assert_eq!(outcome, Outcome::Cancelled);
    // Closing cancels the child's request too; the parent has already finished.
    drop(running);
    release.send(()).unwrap();
    parent.finish();
    child.finish();
}

/// Parent-only validation is a normal tool error, never a child launched under the wrong profile.
#[test]
fn denied_profile_is_a_tool_error() {
    let root = tempdir();
    let parent = Peer::start(vec![
        agent(
            "send",
            json!({"action": "send", "name":"review","profile":"blocked","prompt":"review"}),
        ),
        response(&chat(None)),
    ]);
    let running = configured(
        root.path(),
        json!({
            "parent": lead("m", &parent.url, json!(["reviewer"])),
            "reviewer": profile("m", "http://127.0.0.1:1"),
            "blocked": profile("m", "http://127.0.0.1:1"),
        }),
    );
    finished(&running.prompt(), |_| {});
    drop(running);

    let requests = parent.finish();
    let expected = "profile \"blocked\" cannot be started here; the profiles are reviewer";
    assert!(tool_result(&requests[1], "send").contains(expected));
    assert!(!root.path().join("parent/agents/review").exists());
}

/// A shell store in the same batch resolves into a child's prompt without reading the log.
#[test]
fn addressed_agent_load_is_appended_to_the_child_prompt() {
    let root = tempdir();
    let calls = json!([
        tool_call(
            0,
            "notes",
            "shell",
            json!({"command":"printf 'loaded notes'","store":"notes"})
        ),
        tool_call(
            1,
            "send",
            "agent",
            json!({"action": "send", "name":"review","profile":"reviewer","prompt":"review it","attach":"notes"})
        ),
        tool_call(
            2,
            "wait",
            "agent",
            json!({"action": "wait", "names": ["review"]})
        ),
    ]);
    let parent = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
    let child = Peer::start(vec![response(&chat(None))]);
    let running = configured(
        root.path(),
        json!({
            "parent": lead("m", &parent.url, json!(["reviewer"])),
            "reviewer": profile("m", &child.url),
        }),
    );
    wait_completed(&running.prompt());
    drop(running);
    let requests = child.finish();
    assert!(
        body(&requests[0])["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "user"
                && message["content"] == "review it\n\nloaded notes")
    );
    parent.finish();
}

/// A profile that shows an agent under a name of its own starts the profile
/// that name shadows: the model only ever reads and calls the shadow.
#[test]
fn a_shadowed_agent_name_starts_the_profile_it_shadows() {
    let root = tempdir();
    let parent = Peer::start(vec![
        agent(
            "send",
            json!({"action": "send", "name":"review","profile":"builder","prompt":"review it"}),
        ),
        agent("wait", json!({"action": "wait", "names": ["review"]})),
        response(&chat(None)),
    ]);
    let child = Peer::start(vec![says("child answer")]);
    let running = configured(
        root.path(),
        json!({
            "parent": lead(
                "m",
                &parent.url,
                json!([{"profile": "reviewer", "name": "builder"}])
            ),
            "reviewer": profile("m", &child.url),
        }),
    );
    wait_completed(&running.prompt());
    drop(running);

    // The child ran: the profile the shadow named, not the shadow itself.
    let requests = child.finish();
    assert_eq!(requests.len(), 1);
    let child_records = lh_testkit::records(&root.path().join("parent/agents/review/log.jsonl"));
    let own = child_records
        .iter()
        .find(|record| record["type"] == "grant")
        .unwrap();
    assert_eq!(own["layers"][0]["profile"], "reviewer");
    // Above it sits the parent's own layer, which knows the shadow and
    // the profile behind it.
    assert_eq!(own["layers"][1]["profile"], "parent");
    assert_eq!(own["layers"][1]["agents"], json!(["builder"]));
    assert_eq!(own["layers"][1]["agent_targets"]["builder"], "reviewer");

    // The parent's own log knows its child only as `builder`: that is the
    // name its call carried and the name a later send would leave out.
    let parent_records = lh_testkit::records(&root.path().join("parent/log.jsonl"));
    let told = parent_records
        .iter()
        .find(|record| record["type"] == "child")
        .unwrap();
    assert_eq!(told["name"], "review");
    assert_eq!(told["profile"], "builder");

    // What the registry answers with names the child the parent called it,
    // and the profile that runs it.
    let requests = parent.finish();
    assert!(tool_result(&requests[1], "send").contains("review (reviewer) is on it"));
    assert!(tool_result(&requests[2], "wait").starts_with("review (reviewer): done"));
}

#[test]
fn oversized_agent_prompt_is_a_clear_error_and_never_starts_a_child() {
    use lh_core::{conversation::PROMPT_LIMIT, record::Dispatch};
    use lh_daemon::registry::agents::Ask;

    let root = tempdir();
    let command = format!("head -c {PROMPT_LIMIT} /dev/zero | tr '\\000' x");
    let calls = json!([
        tool_call(
            0,
            "notes",
            "shell",
            json!({"command":command,"store":"notes"})
        ),
        tool_call(
            1,
            "send",
            "agent",
            json!({"action": "send", "name":"review","profile":"reviewer","prompt":"review","attach":"notes"})
        ),
    ]);
    let parent = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
    let running = configured(
        root.path(),
        json!({
            "parent": lead("m", &parent.url, json!(["reviewer"])),
            "reviewer": profile("m", "http://127.0.0.1:1"),
        }),
    );
    finished(&running.prompt(), |_| {});
    let (reply, answer) = mpsc::channel();
    running
        .inbox
        .send(Post::Agent {
            parent: "parent".into(),
            call: "too-large".into(),
            ask: Ask::Send {
                name: "review".into(),
                profile: "reviewer".into(),
                model: None,
                effort: None,
                prompt: "x".repeat(PROMPT_LIMIT + 1),
                directory: "/".into(),
                dispatch: Dispatch {
                    turn: 1,
                    tool_call_id: "too-large".into(),
                    parent_bytes: 100,
                },
                attachment: None,
                grant: std::sync::Arc::new(lh_core::grant::Grant::root(
                    lh_core::grant::Tree {
                        auto: true,
                        running: 1,
                        attended: false,
                    },
                    serde_json::from_value(json!({"profile":"parent", "agents":["reviewer"]}))
                        .unwrap(),
                )),
            },
            reply: Box::new(move |text, ack| {
                let _ = reply.send(text);
                ack.confirm();
            }),
        })
        .unwrap();
    let error = answer.recv_timeout(lh_testkit::HANG).unwrap().unwrap_err();
    assert!(error.contains("must be text of at most 256 KiB"), "{error}");
    drop(running);
    let requests = parent.finish();
    let refused = tool_result(&requests[1], "send");
    assert!(refused.contains("load \"notes\" makes the prompt over 256 KiB"));
    assert!(!root.path().join("parent/agents/review").exists());
}

/// The profile of a session that never asks its provider anything: its
/// shells, and where they run, are all these tests read.
fn shells_only(config: &Path, shells: Value) {
    write(
        config,
        json!({"profiles": {"parent": prof("m", "http://127.0.0.1:1", json!({
            "shells": shells,
        }))}}),
    );
}

/// Where the parent's shells run, by name, as a new view's head says.
fn shell_dirs(running: &Running) -> BTreeMap<String, Option<PathBuf>> {
    let (view, events) = mpsc::sync_channel(8);
    running.mail(Mail::Subscribe {
        after: None,
        view: view.into(),
    });
    let Event::Head { glance, .. } = events.recv_timeout(lh_testkit::HANG).unwrap() else {
        panic!("a head")
    };
    let Glance { shells, .. } = *glance;
    let placed = |shell: &lh_core::argv::Shell| (shell.name.clone(), shell.cwd.clone());

    (shells.iter()).map(placed).collect()
}

/// How a session's turn is worth telling a person about, out of the list.
fn attention(briefs: &[Brief], id: &str) -> Attention {
    let brief = briefs
        .iter()
        .find(|brief| brief.id == id)
        .unwrap_or_else(|| panic!("no brief for {id}"));

    brief.attention()
}

/// The list's last word on each of `ids`, once each has ended a turn and
/// nothing runs in it.
fn settled(list: &Receiver<Down>, ids: &[&str]) -> Vec<Brief> {
    let mut last: BTreeMap<String, Brief> = BTreeMap::new();
    let done = |last: &BTreeMap<String, Brief>| {
        ids.iter().all(|id| {
            last.get(*id)
                .is_some_and(|brief| brief.phase.is_none() && brief.ended.is_some())
        })
    };

    while !done(&last) {
        if let Down::Briefs { briefs } = list.recv_timeout(lh_testkit::HANG).unwrap() {
            for brief in briefs {
                last.insert(brief.id.clone(), brief);
            }
        }
    }

    (ids.iter()).map(|id| last.remove(*id).unwrap()).collect()
}

#[test]
fn a_roots_attendance_outlives_the_owner_that_began_it() {
    let root = tempdir();
    let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    let config = root.path().join("config.yaml");
    write(
        &config,
        json!({"profiles": {"parent": profile("model", &peer.url)}}),
    );

    // Two roots of the same profile: one a person's client began, one a
    // headless client began, each finishing a turn nobody watched.
    let running = Running::new(root.path(), &config);
    let list = running.follow();
    let here = running.root("here", true);
    let tool = running.root("tool", false);
    running.say("here", 1, "go");
    running.say("tool", 1, "go");
    wait_completed(&here);
    wait_completed(&tool);

    let listed = settled(&list, &["here", "tool"]);
    assert_eq!(attention(&listed, "here"), Attention::Unseen);
    assert_eq!(attention(&listed, "tool"), Attention::Idle);
    drop(running);

    // What each began with is in its log, so a new owner reads it and says
    // the same of their ends.
    let running = Running::new(root.path(), &config);
    let list = running.follow();
    assert_eq!(scan::scan(root.path(), &running.inbox).found, 2);
    let listed = settled(&list, &["here", "tool"]);
    assert_eq!(attention(&listed, "here"), Attention::Unseen);
    assert_eq!(attention(&listed, "tool"), Attention::Idle);
    drop(running);

    // A `.brief` cache written by that owner says it too.
    let running = Running::new(root.path(), &config);
    let list = running.follow();
    assert_eq!(scan::scan(root.path(), &running.inbox).found, 2);
    let listed = settled(&list, &["here", "tool"]);
    assert_eq!(attention(&listed, "here"), Attention::Unseen);
    assert_eq!(attention(&listed, "tool"), Attention::Idle);

    drop(running);
    assert_eq!(peer.finish().len(), 2);
}

#[test]
fn a_session_begins_where_each_shell_override_says_it_runs() {
    // An override names a shell by the name of its tool; the others run
    // where their records say, read from where the session began.
    let root = tempdir();
    let other = root.path().join("other");
    fs::create_dir_all(&other).unwrap();
    let config = root.path().join("config.json");
    shells_only(
        &config,
        json!([shell_entry("shell", sh()), shell_entry("box", sh())]),
    );
    let running = Running::new(root.path(), &config);
    drop(running.begin(
        vec![(Some("box".to_owned()), "other".into())],
        Some(root.path().into()),
    ));

    let here = fs::canonicalize(root.path()).unwrap();
    let there = fs::canonicalize(&other).unwrap();
    let dirs = shell_dirs(&running);
    assert_eq!(dirs["box"], Some(there));
    assert_eq!(dirs["shell"], Some(here));

    // The override that names no shell is the profile's first shell's.
    let root = tempdir();
    let work = root.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let config = root.path().join("config.json");
    shells_only(&config, default_shell(sh()));
    let running = Running::new(root.path(), &config);
    drop(running.begin(vec![(None, "work".into())], Some(root.path().into())));

    let moved = fs::canonicalize(&work).unwrap();
    assert_eq!(shell_dirs(&running)["shell"], Some(moved));
}

#[test]
fn a_shell_moves_from_where_it_runs_and_back_to_where_it_ran() {
    let root = tempdir();
    let work = root.path().join("work");
    let other = root.path().join("other");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(&other).unwrap();
    let config = root.path().join("config.json");
    shells_only(&config, default_shell(sh()));
    let running = Running::new(root.path(), &config);
    drop(running.begin(Vec::new(), Some(work.clone())));

    let here = fs::canonicalize(&work).unwrap();
    let there = fs::canonicalize(&other).unwrap();
    let shell = |running: &Running| shell_dirs(running)["shell"].clone();
    assert_eq!(shell(&running), Some(here.clone()));

    // A relative directory is read from where the shell runs now.
    let move_to = |target: &str| SettingsChange {
        shell: Some(("shell".into(), vec![target.into()])),
        ..SettingsChange::default()
    };
    assert_eq!(running.change(2, move_to("../other")), Ok(()));
    assert_eq!(shell(&running), Some(there.clone()));

    // `-` goes back to the directory it ran in before, and again from there.
    assert_eq!(running.change(3, move_to("-")), Ok(()));
    assert_eq!(shell(&running), Some(here));

    assert_eq!(running.change(4, move_to("-")), Ok(()));
    assert_eq!(shell(&running), Some(there));
}

/// An oversized unstored child answer is cut under its status header, and
/// the whole is loadable by the call's number.
#[test]
fn oversized_unstored_child_answer_is_cut_and_loadable_by_number() {
    let root = tempdir();
    let big = big("MARK");
    let wait = json!({"action": "wait", "names": ["review"]});
    let (last, records) = delegate(root.path(), &big, wait, "grep -c MARK_MIDDLE", "1");

    let wait_content = tool_result(&last, "wait");
    assert!(wait_content.starts_with("review (reviewer): done · 1 turn\n"));
    assert!(wait_content.contains("MARK_START"));
    assert!(wait_content.contains("MARK_END"));
    assert!(!wait_content.contains("MARK_MIDDLE"));
    assert!(wait_content.contains("omitted; full output in \"1\""));
    assert!(!wait_content.contains('\u{FFFD}'));
    assert!(tool_result(&last, "loaded").contains("\n1\n"));
    assert_eq!(
        object(root.path(), &logged(&records, "wait")["result"]["value"]),
        big
    );
}

/// `wait { store }` on an oversized child answer omits the body, prints cut-load guidance,
/// and stores the exact bytes on disk for `load`.
#[test]
fn wait_store_on_oversized_child_answer_shows_cut_guidance_and_stores_exact_bytes() {
    let root = tempdir();
    let big = big("MARK");
    let wait = json!({"action": "wait", "names": ["review"],"store":"big"});
    let (last, records) = delegate(root.path(), &big, wait, "grep -c MARK_END", "big");

    let wait_content = tool_result(&last, "wait");
    assert!(wait_content.starts_with("review (reviewer): done · 1 turn\n"));
    assert!(wait_content.contains("stored as \"big\":"));
    assert!(wait_content.contains("(large; bare load cuts)"));
    assert!(!wait_content.contains("MARK_START"));
    assert!(!wait_content.contains("MARK_END"));
    assert!(tool_result(&last, "loaded").contains("\n1\n"));

    let wait = &logged(&records, "wait")["result"];
    assert_eq!(wait["bound"], "big");
    assert_eq!(object(root.path(), &wait["value"]), big);
}

/// Multi-child wait stores each newly-given idle child answer as `{number}/{child}` parts,
/// bounds oversized bodies with `{number}/{child}`, and suppresses parts when already given.
#[test]
fn multi_child_wait_exposes_parts_and_respects_known_given() {
    use std::io::Write;

    let root = tempdir();
    let big_beta = big("BETA");

    let (both_done_tx, both_done_rx) = mpsc::channel();
    let replies = [
        agent(
            "send_a",
            json!({"action": "send", "name":"alpha","profile":"a_prof","prompt":"check alpha"}),
        ),
        agent(
            "send_b",
            json!({"action": "send", "name":"beta","profile":"b_prof","prompt":"check beta"}),
        ),
        agent(
            "wait_both",
            json!({"action": "wait", "names": ["alpha","beta"]}),
        ),
        reply(
            "load_a",
            "shell",
            json!({"command": "cat", "read": "2/alpha"}),
        ),
        reply(
            "load_b",
            "shell",
            json!({"command": "grep -c BETA_END", "read": "2/beta"}),
        ),
        agent(
            "wait_again",
            json!({"action": "wait", "names": ["alpha","beta"]}),
        ),
        agent("stop_idle", json!({"action": "stop", "name": "alpha"})),
        response(&chat(None)),
    ];
    let parent = Peer::serve(replies.len(), move |n, stream| {
        if n == 2 {
            both_done_rx.recv_timeout(lh_testkit::HANG).unwrap();
        }
        stream.write_all(&replies[n]).unwrap();
    });

    let alpha_peer = Peer::start(vec![says("alpha exact answer")]);
    let beta_peer = Peer::start(vec![says(&big_beta)]);
    let running = configured(
        root.path(),
        json!({
            "parent": lead("parent-model", &parent.url, json!(["a_prof", "b_prof"])),
            "a_prof": profile("child-model", &alpha_peer.url),
            "b_prof": profile("child-model", &beta_peer.url),
        }),
    );
    let mut done_children = std::collections::BTreeSet::new();
    let watch = lh_daemon::actor::Sink::new(move |down: lh_session::protocol::Down| {
        if let lh_session::protocol::Down::Briefs { briefs } = down {
            for brief in briefs {
                if matches!(brief.id.as_str(), "parent/alpha" | "parent/beta")
                    && brief.ended.is_some()
                    && brief.phase.is_none()
                {
                    done_children.insert(brief.id);
                }
            }
            if done_children.len() == 2 {
                let _ = both_done_tx.send(());
                return false;
            }
        }
        true
    });
    running.inbox.send(Post::Watch(watch)).unwrap();

    wait_completed(&running.prompt());
    drop(running);
    let requests = parent.finish();
    let last = requests.last().unwrap();

    let wait_both = tool_result(last, "wait_both");
    assert!(wait_both.contains("alpha (a_prof): done · 1 turn\nalpha exact answer"));
    assert!(wait_both.contains("beta (b_prof): done · 1 turn\nBETA_START"));
    assert!(wait_both.contains("omitted; full output in \"2/beta\""));
    assert!(tool_result(last, "load_a").contains("alpha exact answer"));
    assert!(tool_result(last, "load_b").contains("\n1\n"));

    let wait_again = tool_result(last, "wait_again");
    assert_eq!(wait_again, "already given: alpha, beta\n");
    assert!(tool_result(last, "stop_idle").contains("alpha is idle: nothing to stop"));

    let records = lh_testkit::records(&root.path().join("parent/log.jsonl"));
    let wait_both = &logged(&records, "wait_both")["result"];
    assert!(wait_both["value"].is_null());
    let names: Vec<_> = (wait_both["parts"].as_array().unwrap().iter())
        .map(|part| part["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["alpha", "beta"]);
    let expected_bytes = "alpha exact answer".len() + big_beta.len();
    assert_eq!(wait_both["output_bytes"], expected_bytes);

    for id in ["wait_again", "stop_idle"] {
        let result = &logged(&records, id)["result"];
        assert!(result["value"].is_null());
        assert!(result["parts"].as_array().is_none_or(Vec::is_empty));
    }
    assert_eq!(alpha_peer.finish().len(), 1);
    assert_eq!(beta_peer.finish().len(), 1);
}

/// `wait { store, timeout: 0 }` on a still-running child produces no value or binding,
/// and a subsequent `load` of that store name in the same reply is refused.
#[test]
fn wait_store_without_value_leaves_name_unbound_and_refuses_later_load() {
    use std::io::Write;

    let root = tempdir();
    let (started, connected) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let child_reply = says("late answer");
    let child = Peer::serve(1, move |_, stream| {
        started.send(()).unwrap();
        held.recv_timeout(lh_testkit::HANG).unwrap();
        let _ = stream.write_all(&child_reply);
    });

    let wait = json!({"action": "status", "names": ["review"], "store": "pending"});
    let parent = Peer::start(vec![
        agent(
            "send",
            json!({"action": "send", "name":"review","profile":"reviewer","prompt":"work"}),
        ),
        response(&chat(Some(json!([
            tool_call(0, "wait_now", "agent", wait),
            tool_call(
                1,
                "load_pending",
                "shell",
                json!({"command": "cat", "read": "pending"})
            ),
        ])))),
        agent("stop_child", json!({"action": "stop", "name": "review"})),
        response(&chat(None)),
    ]);
    let running = configured(
        root.path(),
        json!({
            "parent": lead("parent-model", &parent.url, json!(["reviewer"])),
            "reviewer": profile("child-model", &child.url),
        }),
    );
    let events = running.prompt();
    connected.recv_timeout(lh_testkit::HANG).unwrap();

    let outcome = finished(&events, |record| {
        if let Record::Message { message, .. } = record
            && message.tool_call_id.as_deref() == Some("stop_child")
        {
            let _ = release.send(());
        }
    });
    assert_eq!(outcome, Outcome::Completed);
    let _ = release.send(());
    drop(running);
    let _ = parent.finish();

    let records = lh_testkit::records(&root.path().join("parent/log.jsonl"));
    let wait = logged(&records, "wait_now");
    assert!(wait["result"]["value"].is_null());
    assert!(wait["result"]["bound"].is_null());
    let wait_content = wait["content"].as_str().unwrap();
    assert!(wait_content.contains("review (reviewer): running"));
    assert!(!wait_content.contains("stored as"));
    assert_eq!(
        logged(&records, "load_pending")["result"]["status"],
        "skipped"
    );
    let _ = child.finish();
}

/// Multi-child `wait` when one child finishes while another still runs emits the preface,
/// exposes only the finished child as `{number}/{child}`, and lets the parent load it.
#[test]
fn multi_child_wait_with_preface_exposes_only_finished_child_part() {
    use std::io::Write;

    let root = tempdir();
    let (beta_started, beta_connected) = mpsc::channel();
    let (release_beta, beta_held) = mpsc::channel();
    let beta_reply = says("beta late");
    let beta_peer = Peer::serve(1, move |_, stream| {
        beta_started.send(()).unwrap();
        beta_held.recv_timeout(lh_testkit::HANG).unwrap();
        let _ = stream.write_all(&beta_reply);
    });
    let alpha_peer = Peer::start(vec![says("alpha done first")]);

    let replies = [
        agent(
            "send_a",
            json!({"action": "send", "name":"alpha","profile":"a_prof","prompt":"go alpha"}),
        ),
        agent(
            "send_b",
            json!({"action": "send", "name":"beta","profile":"b_prof","prompt":"go beta"}),
        ),
        agent(
            "wait_one",
            json!({"action": "wait", "names": ["alpha","beta"]}),
        ),
        reply(
            "load_a",
            "shell",
            json!({"command": "cat", "read": "2/alpha"}),
        ),
        agent("stop_b", json!({"action": "stop", "name": "beta"})),
        response(&chat(None)),
    ];
    let parent = Peer::serve(replies.len(), move |n, stream| {
        if n == 2 {
            beta_connected.recv_timeout(lh_testkit::HANG).unwrap();
        }
        stream.write_all(&replies[n]).unwrap();
    });

    let running = configured(
        root.path(),
        json!({
            "parent": lead("parent-model", &parent.url, json!(["a_prof", "b_prof"])),
            "a_prof": profile("child-model", &alpha_peer.url),
            "b_prof": profile("child-model", &beta_peer.url),
        }),
    );
    let outcome = finished(&running.prompt(), |record| {
        if let Record::Message { message, .. } = record
            && message.tool_call_id.as_deref() == Some("stop_b")
        {
            let _ = release_beta.send(());
        }
    });
    assert_eq!(outcome, Outcome::Completed);
    let _ = release_beta.send(());
    drop(running);
    let requests = parent.finish();
    let last = requests.last().unwrap();

    let wait_one = tool_result(last, "wait_one");
    assert!(wait_one.starts_with("alpha (a_prof): done · 1 turn\nalpha done first"));
    assert!(wait_one.contains("alpha (a_prof): done · 1 turn\nalpha done first"));
    assert!(wait_one.contains("beta (b_prof): running"));
    assert!(tool_result(last, "load_a").contains("alpha done first"));

    let records = lh_testkit::records(&root.path().join("parent/log.jsonl"));
    let wait = &logged(&records, "wait_one")["result"];
    assert!(wait["value"].is_null());
    let parts = wait["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0]["name"], "alpha");
    assert_eq!(wait["output_bytes"], "alpha done first".len());
    assert_eq!(alpha_peer.finish().len(), 1);
    let _ = beta_peer.finish();
}

impl Running {
    /// Submits a prompt to the parent session and waits for the actor's verdict.
    fn submit_prompt(&self, key: u64, text: &str) -> lh_daemon::actor::Taken {
        let (sender, taken) = mpsc::channel();
        let input = Input::Prompt {
            client: "0123456789abcdef".into(),
            key,
            own: None,
            attended: false,
            grant: None,
            text: text.into(),
            files: Vec::new(),
            origin: InputOrigin::View,
        };
        self.mail(Mail::Submit {
            input,
            load: Vec::new(),
            attached: Vec::new(),
            taken: sender.into(),
            uploads: Vec::new(),
            mark: 0,
        });

        taken.recv_timeout(lh_testkit::HANG).unwrap()
    }
}

/// Editing the live root session's profile (including via a referenced rules
/// file) takes effect on the next turn without restarting the daemon.
#[test]
fn editing_session_profile_takes_effect_on_next_turn() {
    let root = tempdir();
    let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    let rules = root.path().join("rules.md");
    let config = root.path().join("config.yaml");
    fs::write(&rules, "rule one").unwrap();
    write(
        &config,
        json!({"profiles": {
            "parent": prof("model-v1", &peer.url, json!({
                "rules": [rules.to_str().unwrap()],
            }))
        }}),
    );

    let running = Running::new(root.path(), &config);
    let events = running.begin(Vec::new(), None);
    assert_eq!(running.submit_prompt(1, "hello"), Ok(()));
    wait_completed(&events);

    // Edit both the model in config.yaml and the referenced rules file while
    // the root actor sits idle.
    fs::write(&rules, "rule two updated").unwrap();
    write(
        &config,
        json!({"profiles": {
            "parent": prof("model-v2-updated", &peer.url, json!({
                "rules": [rules.to_str().unwrap()],
            }))
        }}),
    );

    assert_eq!(running.submit_prompt(2, "again"), Ok(()));
    wait_completed(&events);
    drop(running);

    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    let first = body(&requests[0]);
    let second = body(&requests[1]);
    assert_eq!(first["model"], "model-v1");
    assert_eq!(first["messages"][0]["content"], "rule one");
    assert_eq!(second["model"], "model-v2-updated");
    assert_eq!(second["messages"][0]["content"], "rule two updated");

    let records = lh_testkit::records(&root.path().join("parent/log.jsonl"));
    let frames = records.iter().filter(|r| r["type"] == "frame").count();
    assert_eq!(frames, 2);
}

/// Child sessions are carved out of their parent and skip config-freshness
/// reloads even when their profile is edited on disk.
#[test]
fn editing_config_does_not_affect_child_sessions() {
    let root = tempdir();
    let parent_peer = Peer::start(vec![
        agent(
            "send_1",
            json!({"action": "send", "name": "review", "profile": "reviewer", "prompt": "first review"}),
        ),
        agent("wait_1", json!({"action": "wait", "names": ["review"]})),
        response(&chat(None)),
        agent(
            "send_2",
            json!({"action": "send", "name": "review", "prompt": "second review"}),
        ),
        agent("wait_2", json!({"action": "wait", "names": ["review"]})),
        response(&chat(None)),
    ]);
    let child_peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    let config = root.path().join("config.yaml");
    write(
        &config,
        json!({"profiles": {
            "parent": prof("parent-model", &parent_peer.url, json!({
                "agents": ["reviewer"],
            })),
            "reviewer": profile("child-v1", &child_peer.url),
        }}),
    );

    let running = Running::new(root.path(), &config);
    let events = running.begin(Vec::new(), None);
    assert_eq!(running.submit_prompt(1, "delegate 1"), Ok(()));
    wait_completed(&events);

    // Edit the child's profile on disk while both parent and child are idle.
    write(
        &config,
        json!({"profiles": {
            "parent": prof("parent-model", &parent_peer.url, json!({
                "agents": ["reviewer"],
            })),
            "reviewer": profile("child-v2-edited", &child_peer.url),
        }}),
    );

    assert_eq!(running.submit_prompt(2, "delegate 2"), Ok(()));
    wait_completed(&events);
    drop(running);

    let _ = parent_peer.finish();
    let child_requests = child_peer.finish();
    assert_eq!(child_requests.len(), 2);
    assert_eq!(body(&child_requests[0])["model"], "child-v1");
    assert_eq!(body(&child_requests[1])["model"], "child-v1");

    let child_records = lh_testkit::records(&root.path().join("parent/agents/review/log.jsonl"));
    let child_frames = child_records
        .iter()
        .filter(|r| r["type"] == "frame")
        .count();
    assert_eq!(child_frames, 1);
}

/// Invalid edited configuration refuses the next turn cleanly without crashing
/// the actor or daemon, and fixing the file lets subsequent turns proceed.
#[test]
fn invalid_edited_config_refuses_turn_cleanly_and_recovers_after_fix() {
    let root = tempdir();
    let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    let config = root.path().join("config.yaml");
    write(
        &config,
        json!({"profiles": {
            "parent": profile("model-v1", &peer.url),
        }}),
    );

    let running = Running::new(root.path(), &config);
    let events = running.begin(Vec::new(), None);
    assert_eq!(running.submit_prompt(1, "hello"), Ok(()));
    wait_completed(&events);

    // Break config.yaml with invalid syntax.
    fs::write(&config, "profiles:\n  parent:\n    - [unclosed\n").unwrap();
    let refused = running.submit_prompt(2, "while broken");
    assert!(refused.is_err(), "broken config should refuse the turn");

    // Fix config.yaml with an updated model and retry on the same live actor.
    write(
        &config,
        json!({"profiles": {
            "parent": profile("model-recovered", &peer.url),
        }}),
    );
    assert_eq!(running.submit_prompt(3, "after fix"), Ok(()));
    wait_completed(&events);
    drop(running);

    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(body(&requests[0])["model"], "model-v1");
    assert_eq!(body(&requests[1])["model"], "model-recovered");
}

impl Running {
    /// As `with_options`, with the headless `options` attached to `id` rather
    /// than to the parent, so a reopen of that child names its model.
    fn with_root_at(id: &str, config: &Path, root: &Path, options: Options) -> Self {
        let clock = Clock::test(None);
        let host = Host::new(config, clock.clone()).with_root(id.into(), options);
        let (registry, mailbox) = Registry::new(root.into(), host, LIVE_BUDGET);
        let inbox = registry.inbox();
        let thread = std::thread::spawn(move || registry.run(mailbox, || clock.moment()));
        Self {
            inbox,
            thread: Some(thread),
        }
    }

    fn with_options(root: &Path, config: &Path, options: Options) -> Self {
        let clock = Clock::test(None);
        let host = Host::new(config, clock.clone()).with_root("parent".into(), options);
        let (registry, mailbox) = Registry::new(root.into(), host, LIVE_BUDGET);
        let inbox = registry.inbox();
        let thread = std::thread::spawn(move || registry.run(mailbox, || clock.moment()));
        Self {
            inbox,
            thread: Some(thread),
        }
    }

    fn warm(&self, _key: u64) -> lh_daemon::actor::Taken {
        let (sender, done) = mpsc::channel();
        let input = Input::Warm {};
        self.mail(Mail::Warm {
            input,
            done: sender.into(),
        });

        done.recv_timeout(lh_testkit::HANG).unwrap()
    }
}

/// Launch-time `--model`, `--effort` and `--shell` overrides and an
/// in-session `/effort` survive edits of what the session does not use
/// (theme, keys, another profile: no new frame) and repeated edits of its
/// rules. The model named is a record of the file: the session's requests
/// carry that record's id, not the one its profile names.
#[test]
fn overrides_survive_repeated_config_refreshes() {
    let root = tempdir();
    let work = root.path().join("work");
    fs::create_dir(&work).unwrap();
    let peer = Peer::start((0..4).map(|_| response(&chat(None))).collect());
    let rules = root.path().join("rules.md");
    let config = root.path().join("config.yaml");
    let edit = |theme: &str, keys: Value, other: &str, rules_text: &str| {
        fs::write(&rules, rules_text).unwrap();
        write(
            &config,
            json!({"theme": theme, "keys": keys, "models": {
                "override": {"id": "override-model", "provider": {"endpoint": &peer.url}},
            }, "profiles": {
                "parent": prof("default-model", &peer.url, json!({
                    "effort": "low",
                    "shells": default_shell(sh()),
                    "rules": [rules.to_str().unwrap()],
                })),
                "other": profile(other, &peer.url),
            }}),
        );
    };
    edit("dark", json!({}), "other-v1", "rules v1");

    let options = Options {
        model: Some("override".into()),
        effort: Some(lh_core::model::Effort::High),
        auto: true,
        ..Options::default()
    };
    let running = Running::with_options(root.path(), &config, options);
    let events = running.begin(
        vec![(None, work.to_str().unwrap().into())],
        Some(root.path().into()),
    );
    assert_eq!(running.submit_prompt(1, "turn 1"), Ok(()));
    wait_completed(&events);

    edit("light", json!({"ctrl+n": "new"}), "other-v2", "rules v1");
    assert_eq!(running.submit_prompt(2, "turn 2"), Ok(()));
    wait_completed(&events);

    let medium = SettingsChange {
        effort: Some(Some(lh_core::model::Effort::Medium)),
        ..SettingsChange::default()
    };
    assert_eq!(running.change(3, medium), Ok(()));
    for (key, text) in [(4, "rules v2"), (5, "rules v3")] {
        edit("light", json!({"ctrl+n": "new"}), "other-v2", text);
        assert_eq!(running.submit_prompt(key, text), Ok(()));
        wait_completed(&events);
    }
    drop(running);

    let requests = peer.finish();
    let sent: Vec<_> = (requests.iter().map(body))
        .map(|body| {
            assert_eq!(body["model"], "override-model");
            let rules = body["messages"][0]["content"].as_str().unwrap().to_owned();
            (body["reasoning_effort"].as_str().unwrap().to_owned(), rules)
        })
        .collect();
    let expected = [
        ("high", "rules v1"),
        ("high", "rules v1"),
        ("medium", "rules v2"),
        ("medium", "rules v3"),
    ];
    assert_eq!(sent, expected.map(|(e, r)| (e.to_owned(), r.to_owned())));

    let records = lh_testkit::records(&root.path().join("parent/log.jsonl"));
    let count = |kind: &str| (records.iter()).filter(|r| r["type"] == kind).count();
    // The first frame, then one for each rules edit; none for the rest.
    assert_eq!(count("frame"), 3);
    let cwd = records[0]["shells"][0]["cwd"].as_str().unwrap();
    assert_eq!(Path::new(cwd), fs::canonicalize(&work).unwrap());
    let shells_rewritten =
        (records.iter()).any(|r| r["type"] == "settings" && !r["shells"].is_null());
    assert!(!shells_rewritten);
}

/// `Warm` skips refresh when nothing is warmable (empty draft), refuses cleanly
/// on broken config without hanging `done`, and picks up fixed config.
#[test]
fn warm_skips_refresh_on_draft_and_handles_broken_and_fixed_config() {
    let root = tempdir();
    let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    let config = root.path().join("config.yaml");
    write(
        &config,
        json!({"profiles": {
            "parent": profile("model-v1", &peer.url),
        }}),
    );

    let running = Running::new(root.path(), &config);
    let events = running.begin(Vec::new(), None);

    // Edit config while session is still an empty draft, then attempt Warm.
    write(
        &config,
        json!({"profiles": {
            "parent": profile("model-v2", &peer.url),
        }}),
    );
    let refused = running.warm(1);
    assert!(refused.is_err(), "empty draft cannot warm");
    // Draft must remain unpromoted with no extra frame written.
    assert!(!root.path().join("parent/log.jsonl").exists());

    // Now start turn 1 so the session has context (picks up model-v2).
    assert_eq!(running.submit_prompt(2, "turn 1"), Ok(()));
    wait_completed(&events);

    // Break config.yaml and send Warm: `done` must receive Err cleanly.
    fs::write(
        &config,
        "profiles:
  parent:
    - [broken
",
    )
    .unwrap();
    let broken = running.warm(3);
    assert!(broken.is_err(), "broken config must fail Warm cleanly");

    // Fix config.yaml with a new model and Warm again.
    write(
        &config,
        json!({"profiles": {
            "parent": profile("model-warmed", &peer.url),
        }}),
    );
    assert_eq!(running.warm(4), Ok(()));
    drop(running);

    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(body(&requests[0])["model"], "model-v2");
    assert_eq!(body(&requests[1])["model"], "model-warmed");
}

/// Editing a non-frame profile field (such as `policy`) takes effect on the
/// next turn with zero extra `Record::Frame` entries.
#[test]
fn non_frame_profile_edit_takes_effect_without_frame_churn() {
    let root = tempdir();
    let peer = Peer::start(vec![
        response(&chat(None)),
        reply("call_1", "shell", json!({"command": "echo hi"})),
        response(&chat(None)),
    ]);
    let config = root.path().join("config.yaml");
    write(
        &config,
        json!({"profiles": {
            "parent": prof("model-v1", &peer.url, json!({
                "shells": default_shell(sh()),
            }))
        }}),
    );

    let running = Running::new(root.path(), &config);
    let events = running.begin(Vec::new(), None);
    assert_eq!(running.submit_prompt(1, "turn 1"), Ok(()));
    wait_completed(&events);

    // Add a deny policy rule without changing model, instructions, or tools.
    write(
        &config,
        json!({"profiles": {
            "parent": prof("model-v1", &peer.url, json!({
                "shells": default_shell(sh()),
                "policy": {"shell": "deny"},
            }))
        }}),
    );
    assert_eq!(running.submit_prompt(2, "turn 2"), Ok(()));
    wait_completed(&events);
    drop(running);

    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    // The tool call in turn 2 must have been denied by the refreshed policy.
    let denied = tool_result(&requests[2], "call_1");
    assert!(denied.contains("denied"), "{denied}");

    let records = lh_testkit::records(&root.path().join("parent/log.jsonl"));
    let frames = records.iter().filter(|r| r["type"] == "frame").count();
    let grants = records.iter().filter(|r| r["type"] == "grant").count();
    assert_eq!(frames, 1, "non-frame edit must not write a duplicate frame");
    assert_eq!(grants, 2, "updated policy must write a new grant record");
}

/// Editing `config.yaml` while a turn is in flight does not reload mid-turn
/// (even if a prompt is queued); the edit takes effect on the next idle turn.
#[test]
fn editing_config_while_busy_defers_refresh_until_next_idle_turn() {
    use std::io::Write;

    let root = tempdir();
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let reply = response(&chat(None));
    let call_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = call_count.clone();
    let peer = Peer::serve(3, move |_, stream| {
        let n = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 0 {
            started_tx.send(()).unwrap();
            release_rx.recv_timeout(lh_testkit::HANG).unwrap();
        }
        let _ = stream.write_all(&reply);
    });
    let config = root.path().join("config.yaml");
    write(
        &config,
        json!({"profiles": {
            "parent": profile("model-v1", &peer.url),
        }}),
    );

    let running = Running::new(root.path(), &config);
    let events = running.begin(Vec::new(), None);
    assert_eq!(running.submit_prompt(1, "in-flight"), Ok(()));
    started_rx.recv_timeout(lh_testkit::HANG).unwrap();

    // Edit config while turn 1 is in flight and queue turn 2 while still busy.
    write(
        &config,
        json!({"profiles": {
            "parent": profile("model-v2-after-busy", &peer.url),
        }}),
    );
    assert_eq!(running.submit_prompt(2, "queued while busy"), Ok(()));

    // Release turn 1; the queued prompt continues inside the same turn without mid-turn reload.
    release_tx.send(()).unwrap();
    wait_completed(&events);

    // Now the actor is idle: turn 3 picks up model-v2-after-busy.
    assert_eq!(running.submit_prompt(3, "idle after busy"), Ok(()));
    wait_completed(&events);
    drop(running);

    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    assert_eq!(body(&requests[0])["model"], "model-v1");
    assert_eq!(body(&requests[1])["model"], "model-v1");
    assert_eq!(body(&requests[2])["model"], "model-v2-after-busy");
}

#[test]
fn editing_agent_description_and_profile_effort_refreshes_on_next_turn() {
    let root = tempdir();
    let config = root.path().join("config.yaml");
    let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    write(
        &config,
        json!({"profiles": {
            "parent": prof("model-v1", &peer.url, json!({
                "effort": "low",
                "agents": ["worker"],
            })),
            "worker": prof("worker-model", &peer.url, json!({
                "description": "Initial triage",
            }))
        }}),
    );

    let running = Running::new(root.path(), &config);
    let events = running.begin(Vec::new(), None);
    assert_eq!(running.submit_prompt(1, "turn one"), Ok(()));
    wait_completed(&events);

    write(
        &config,
        json!({"profiles": {
            "parent": prof("model-v1", &peer.url, json!({
                "effort": "high",
                "agents": ["worker"],
            })),
            "worker": prof("worker-model", &peer.url, json!({
                "description": "Updated deep analysis",
            }))
        }}),
    );

    assert_eq!(running.submit_prompt(2, "turn two"), Ok(()));
    wait_completed(&events);
    drop(running);

    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    let first = body(&requests[0]);
    let second = body(&requests[1]);
    assert_eq!(first["reasoning_effort"], "low");
    assert_eq!(second["reasoning_effort"], "high");
    assert!(first.to_string().contains("Initial triage"));
    assert!(second.to_string().contains("Updated deep analysis"));
}

#[test]
fn resuming_saved_session_reconciles_obsolete_effort_when_profile_efforts_narrow() {
    let root = tempdir();
    let config = root.path().join("config.yaml");
    let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    let mut first_profile = prof("model-v1", &peer.url, json!({"effort": "high"}));
    first_profile["model"]["efforts"] = json!(["low", "medium", "high"]);
    write(&config, json!({"profiles": {"parent": first_profile}}));

    let running = Running::new(root.path(), &config);
    let events = running.begin(Vec::new(), None);
    assert_eq!(running.submit_prompt(1, "turn one"), Ok(()));
    wait_completed(&events);
    drop(running);

    // Narrow offered efforts and change model before cold-resuming the saved session.
    let mut second_profile = prof("model-v2", &peer.url, json!({"effort": "medium"}));
    second_profile["model"]["efforts"] = json!(["low", "medium"]);
    write(&config, json!({"profiles": {"parent": second_profile}}));

    let resumed = Running::new(root.path(), &config);
    let (view, events) = mpsc::sync_channel(256);
    resumed.mail(Mail::Subscribe {
        after: None,
        view: view.into(),
    });
    assert_eq!(resumed.submit_prompt(2, "turn two"), Ok(()));
    wait_completed(&events);
    drop(resumed);

    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    let first = body(&requests[0]);
    let second = body(&requests[1]);
    assert_eq!(first["model"], "model-v1");
    assert_eq!(first["reasoning_effort"], "high");
    assert_eq!(second["model"], "model-v2");
    assert_eq!(second["reasoning_effort"], "medium");
}

#[test]
fn agent_send_forwards_attached_media_to_vision_child_and_refuses_text_only_child() {
    let png: Vec<u8> = lh_testkit::png();
    let root = tempdir();
    let calls = json!([
        tool_call(
            0,
            "send_ok",
            "agent",
            json!({"action": "send", "name":"vision","profile":"vision","prompt":"inspect this","attach":"shot.png"})
        ),
        tool_call(
            1,
            "send_no",
            "agent",
            json!({"action": "send", "name":"plain","profile":"plain","prompt":"inspect this","attach":"shot.png"})
        ),
        tool_call(
            2,
            "wait",
            "agent",
            json!({"action": "wait", "names": ["vision"]})
        ),
    ]);
    let parent = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
    let vision_child = Peer::start(vec![response(&chat(None))]);

    let mut parent_prof = lead("m", &parent.url, json!(["vision", "plain"]));
    parent_prof["model"]["media"] = json!(["image/png"]);
    let mut vision_prof = profile("m", &vision_child.url);
    vision_prof["model"]["media"] = json!(["image/png"]);
    let plain_prof = profile("m", "http://127.0.0.1:1");

    let running = configured(
        root.path(),
        json!({
            "parent": parent_prof,
            "vision": vision_prof,
            "plain": plain_prof,
        }),
    );

    let view = running.begin(Vec::new(), None);

    // Upload the PNG to parent and submit a prompt carrying it.
    let (up_tx, up_rx) = mpsc::channel();
    running.mail(Mail::Upload {
        name: "shot.png".into(),
        bytes: png.clone(),
        reply: up_tx.into(),
    });
    let uploaded = up_rx.recv_timeout(lh_testkit::HANG).unwrap().unwrap();
    let (done_tx, done_rx) = mpsc::channel();
    running.mail(Mail::Submit {
        input: Input::Prompt {
            own: None,
            files: Vec::new(),
            attended: true,
            client: "0123456789abcdef".into(),
            key: 1,
            text: "forward shot.png".into(),
            origin: lh_core::record::InputOrigin::View,
            grant: None,
        },
        load: Vec::new(),
        attached: vec![lh_session::protocol::Attached {
            id: uploaded.id,
            name: uploaded.name,
        }],
        uploads: Vec::new(),
        mark: 0,
        taken: done_tx.into(),
    });
    done_rx.recv().unwrap().unwrap();
    wait_completed(&view);
    drop(running);

    let child_reqs = vision_child.finish();
    let child_body = body(&child_reqs[0]).to_string();
    assert!(child_body.contains("shot.png"), "{child_body}");
    assert!(
        child_body.contains("data:image/png;base64,"),
        "{child_body}"
    );

    let parent_reqs = parent.finish();
    let refused = tool_result(&parent_reqs[1], "send_no");
    assert!(refused.contains("is not text"), "{refused}");
}

/// A child's model is fixed for life. The fixture: a root `parent` on `override`
/// whose agent `review` is born on `override` through its entry, and a second
/// model `other` the reopens name.
fn fixed_child_config(root: &Path, url: &str) -> PathBuf {
    let config = root.join("config.json");
    write(
        &config,
        json!({
            "models": {
                "override": {"id": "override-model", "provider": {"endpoint": url}},
                "other": {"id": "other-model", "provider": {"endpoint": url}},
            },
            "profiles": {
                "parent": lead("base-model", url, json!([{"profile": "reviewer", "name": "review"}])),
                "reviewer": {"shells": default_shell(sh())},
            },
        }),
    );
    config
}

/// Starts the parent on `override` and runs its child `review` to idle, so the
/// child exists with `override` as its kept model.
fn born_child(root: &Path, config: &Path) {
    let options = Options {
        model: Some("override".into()),
        auto: true,
        ..Options::default()
    };
    let running = Running::with_options(root, config, options);
    wait_completed(&running.prompt());
    drop(running);
}

/// A reopen of child `parent/review` that names `model` for it.
fn reopen_child(root: &Path, config: &Path, model: &str) -> Running {
    let options = Options {
        model: Some(model.into()),
        auto: true,
        ..Options::default()
    };
    Running::with_root_at("parent/review", config, root, options)
}

/// A child reopened by a client that names the model it already runs on, in
/// the spelling the client writes, is accepted: the same canonical model, so
/// no refusal, and the child keeps running on `override-model`.
#[test]
fn a_child_reopen_naming_its_own_model_is_accepted() {
    let root = tempdir();
    let peer = Peer::start(vec![
        agent(
            "send",
            json!({"action": "send", "name":"review","profile":"reviewer","prompt":"review it"}),
        ),
        says("looked"),
        agent("wait", json!({"action": "wait", "names": ["review"]})),
        says("unused"),
        says("again"),
    ]);
    let config = fixed_child_config(root.path(), &peer.url);
    born_child(root.path(), &config);

    let reopened = reopen_child(root.path(), &config, "override");
    let events = reopened.events("parent/review");
    assert!(
        !matches!(events.recv_timeout(lh_testkit::HANG), Ok(Event::Fault(_))),
        "the same model is no change, so no refusal"
    );
    drop(reopened);
}

/// A child reopened naming a different model is refused with `SettingsChanged`,
/// as a changed name or effort is, and nothing runs on the refused model.
#[test]
fn a_child_refuses_a_reopen_that_names_another_model() {
    let root = tempdir();
    let peer = Peer::start(vec![
        agent(
            "send",
            json!({"action": "send", "name":"review","profile":"reviewer","prompt":"review it"}),
        ),
        says("looked"),
        agent("wait", json!({"action": "wait", "names": ["review"]})),
        says("unused"),
    ]);
    let config = fixed_child_config(root.path(), &peer.url);
    born_child(root.path(), &config);

    let reopened = reopen_child(root.path(), &config, "other");
    let Ok(Event::Fault(fault)) = reopened
        .events("parent/review")
        .recv_timeout(lh_testkit::HANG)
    else {
        panic!("a child reopen naming another model must fault");
    };
    assert!(fault.code.contains("SettingsChanged"), "{fault}");
    drop(reopened);

    // The birth ran on `override-model`; nothing ran on the refused model.
    let requests = peer.finish();
    assert!(
        requests
            .iter()
            .all(|request| body(request)["model"] != "other-model"),
        "no request may run on the refused model"
    );
}

/// A root reopened naming a different model runs on it, and that model becomes
/// the chosen one: a later reopen with no name keeps it.
#[test]
fn a_root_reopen_naming_another_model_switches_it() {
    let root = tempdir();
    let peer = Peer::start(vec![says("one"), says("two"), says("three")]);
    let config = keeps_config(root.path(), &peer.url, json!({}));
    let first = Options {
        model: Some("override".into()),
        auto: true,
        ..Options::default()
    };
    let running = Running::with_options(root.path(), &config, first);
    let events = running.begin(Vec::new(), None);
    assert_eq!(running.submit_prompt(1, "first"), Ok(()));
    wait_completed(&events);
    drop(running);

    let switched = Options {
        model: Some("base".into()),
        auto: true,
        ..Options::default()
    };
    let reopened = Running::with_options(root.path(), &config, switched);
    let events = reopened.begin(Vec::new(), None);
    assert_eq!(reopened.submit_prompt(2, "second"), Ok(()));
    wait_completed(&events);
    drop(reopened);

    let kept = Running::new(root.path(), &config);
    let events = kept.begin(Vec::new(), None);
    assert_eq!(kept.submit_prompt(3, "third"), Ok(()));
    wait_completed(&events);
    drop(kept);

    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    assert_eq!(body(&requests[0])["model"], "override-model");
    assert_eq!(
        body(&requests[1])["model"],
        "base-model",
        "the named model runs"
    );
    assert_eq!(
        body(&requests[2])["model"],
        "base-model",
        "and becomes the chosen one"
    );
}

/// The settings records the root's log holds now.
fn settings_records(root: &Path) -> usize {
    lh_testkit::records(&root.join("parent/log.jsonl"))
        .iter()
        .filter(|record| record["type"] == "settings")
        .count()
}

/// A root reopened naming the model it already runs on, or naming none, writes
/// no settings record: the same model is no change, and no name keeps it.
#[test]
fn a_root_reopen_naming_the_same_or_no_model_appends_no_settings_record() {
    let root = tempdir();
    let peer = Peer::start(vec![says("one"), says("two"), says("three")]);
    let config = keeps_config(root.path(), &peer.url, json!({}));

    let first = Options {
        model: Some("override".into()),
        auto: true,
        ..Options::default()
    };
    let running = Running::with_options(root.path(), &config, first);
    let events = running.begin(Vec::new(), None);
    assert_eq!(running.submit_prompt(1, "first"), Ok(()));
    wait_completed(&events);
    drop(running);
    let before = settings_records(root.path());

    let same = Options {
        model: Some("override".into()),
        auto: true,
        ..Options::default()
    };
    let reopened = Running::with_options(root.path(), &config, same);
    let events = reopened.begin(Vec::new(), None);
    assert_eq!(reopened.submit_prompt(2, "second"), Ok(()));
    wait_completed(&events);
    drop(reopened);
    assert!(before > 0, "the baseline must count the opening record");
    assert_eq!(
        settings_records(root.path()),
        before,
        "a reopen naming the model it runs on appends no settings record"
    );

    let kept = Running::new(root.path(), &config);
    let events = kept.begin(Vec::new(), None);
    assert_eq!(kept.submit_prompt(3, "third"), Ok(()));
    wait_completed(&events);
    drop(kept);
    assert_eq!(
        settings_records(root.path()),
        before,
        "a reopen naming no model appends no settings record"
    );

    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        assert_eq!(body(request)["model"], "override-model");
    }
}
