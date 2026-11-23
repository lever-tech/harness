//! Real configured actors and asynchronous child calls through the registry.
use lh_core::record::InputOrigin;
use lh_daemon::{
    actor::Mail,
    registry::{Post, Registry},
    sessions::{Host, LIVE_BUDGET, Options},
};
use lh_host::clock::Clock;
use lh_session::machine::settings::SettingsChange;
use lh_session::{
    machine::Input,
    protocol::{Event, Glance},
    record::{Outcome, Record},
};
use lh_testkit::{
    Peer, body, chat, default_shell, events, profile_wire, response, sh, shell_entry, tempdir,
    write,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, Sender},
    thread::JoinHandle,
};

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
            taken: sender.into(),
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

/// Encodes one agent call without replacing the actual provider decoder.
fn agent(id: &str, arguments: Value) -> Vec<u8> {
    response(&chat(Some(
        json!([{"index":0,"id":id,"type":"function","function":{
            "name":"agent","arguments":arguments.to_string()
        }}]),
    )))
}

/// The parent sends, waits without a worker thread, and receives the child's answer as context.
#[test]
fn send_and_wait_put_child_answer_in_parent_context() {
    let root = tempdir();
    let parent = Peer::start(vec![
        agent(
            "send",
            json!({"name":"review","profile":"reviewer","prompt":"review it"}),
        ),
        agent("wait", json!({"wait":["review"],"store":"answer"})),
        response(&chat(Some(
            json!([{"index":0,"id":"loaded","type":"function","function":{"name":"shell","arguments":json!({"command":"cat","load":"answer"}).to_string()}}]),
        ))),
        response(&chat(None)),
    ]);
    let answer = events(&[
        json!({"choices":[{"index":0,"delta":{"content":"child answer"},"finish_reason":"stop"}]}),
    ]) + "data: [DONE]\n\n";
    let child = Peer::start(vec![response(&answer)]);
    let config = root.path().join("config.json");
    write(
        &config,
        json!({"profiles":{
            "parent": {
                "model": {"id": "parent-model", "provider": {"endpoint": parent.url, "wire": "chat_completions"}},
                "shells": default_shell(sh()),
                "agents": ["reviewer"],
            },
            "reviewer": {
                "model": {"id": "child-model", "provider": {"endpoint": child.url, "wire": "chat_completions"}},
                "shells": [shell_entry("box", sh())],
            },
        }}),
    );
    let running = Running::new(root.path(), &config);
    let events = running.prompt();
    loop {
        let event = events
            .recv_timeout(lh_testkit::HANG)
            .expect("parent did not finish");
        match event {
            Event::Record { record, .. } => {
                if let Record::Done(done) = record.as_ref() {
                    assert_eq!(done.outcome, Outcome::Completed);
                    break;
                }
            }
            Event::Fault(error) => panic!("{error}"),
            _ => {}
        }
    }
    drop(running);
    let requests = parent.finish();
    let messages = body(&requests[3])["messages"].as_array().unwrap().clone();
    let wait_message = messages
        .iter()
        .find(|message| message["tool_call_id"] == "wait")
        .unwrap();
    let wait_content = wait_message["content"].as_str().unwrap();
    assert!(wait_content.starts_with("review (reviewer): done · 1 turn\n"));
    assert!(wait_content.contains("stored as \"answer\": 12 bytes, 0 lines"));
    assert!(!wait_content.contains("child answer"));

    let loaded_message = messages
        .iter()
        .find(|message| message["tool_call_id"] == "loaded")
        .unwrap();
    assert!(
        loaded_message["content"]
            .as_str()
            .unwrap()
            .contains("child answer")
    );
    let parent_records = lh_testkit::records(&root.path().join("parent/log.jsonl"));
    let child_records = lh_testkit::records(&root.path().join("parent/agents/review/log.jsonl"));

    // An agent's shells are its own profile's, their lines run where its
    // parent's were.
    let directory = parent_records[0]["directory"].clone();
    let through = json!(["env", "-C", directory, "/bin/sh", "-c"]);
    let shell = |name: &str| json!([{"name": name, "launcher": through, "cwd": directory}]);

    assert_eq!(parent_records[0]["shells"], shell("shell"));
    assert_eq!(child_records[0]["shells"], shell("box"));
    assert_eq!(child_records[0]["directory"], directory);

    let parent_grant = parent_records
        .iter()
        .find(|record| record["type"] == "grant")
        .unwrap();
    let child_grant = child_records
        .iter()
        .find(|record| record["type"] == "grant")
        .unwrap();
    assert_eq!(child_grant["layers"].as_array().unwrap().len(), 2);
    assert_eq!(child_grant["tree"], parent_grant["tree"]);
    assert_eq!(child_grant["tree"]["auto"], true);
    let value = parent_records
        .iter()
        .find_map(|record| {
            (record["message"]["tool_call_id"] == "wait")
                .then(|| record["message"]["result"]["value"].clone())
        })
        .unwrap();
    let wait = parent_records
        .iter()
        .find(|record| record["message"]["tool_call_id"] == "wait")
        .unwrap();
    assert_eq!(wait["message"]["result"]["bound"], "answer");
    let sent = parent_records
        .iter()
        .find(|record| record["message"]["tool_call_id"] == "send")
        .unwrap();
    assert!(sent["message"]["result"]["value"].is_null());
    let loaded = parent_records
        .iter()
        .find(|record| record["message"]["tool_call_id"] == "loaded")
        .unwrap();
    assert_eq!(loaded["message"]["result"]["value"], value);
    let value: lh_core::value::Ref = serde_json::from_value(value).unwrap();
    let objects = lh_host::objects::Objects::open(&root.path().join("parent")).unwrap();
    objects.verify(&value).unwrap();
    assert!(std::fs::read_to_string(objects.path(&value.id)).unwrap() == "child answer");
    assert!(!root.path().join("parent/tool-1.bin").exists());
    assert_eq!(child.finish().len(), 1);
}

/// Stop cancels an asynchronous wait while the child is still waiting for its provider.
#[test]
fn stop_parent_releases_agent_wait_without_waiting_for_child() {
    let root = tempdir();
    let parent = Peer::start(vec![
        agent(
            "send",
            json!({"name":"review","profile":"reviewer","prompt":"review"}),
        ),
        agent("wait", json!({"wait":["review"]})),
    ]);
    let (started, connected) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let child = Peer::serve(1, move |_, _| {
        started.send(()).unwrap();
        held.recv_timeout(lh_testkit::HANG).unwrap();
    });
    let config = root.path().join("config.json");
    write(
        &config,
        json!({"profiles":{
            "parent": {
                "model": {"id": "m", "provider": {"endpoint": parent.url, "wire": "chat_completions"}},
                "shells": default_shell(sh()),
                "agents": ["reviewer"],
            },
            "reviewer": profile_wire("m", &child.url, "chat_completions"),
        }}),
    );
    let running = Running::new(root.path(), &config);
    let events = running.prompt();
    connected.recv_timeout(lh_testkit::HANG).unwrap();
    let mut stopped = false;
    loop {
        match events.recv_timeout(lh_testkit::HANG).unwrap() {
            Event::Record { record, .. } => match record.as_ref() {
                Record::Message { message, .. }
                    if message.tool_calls.iter().any(|call| call.id == "wait") =>
                {
                    running.mail(Mail::Input(Input::Stop));
                    stopped = true;
                }
                Record::Done(done) => {
                    assert!(stopped);
                    assert_eq!(done.outcome, Outcome::Cancelled);
                    break;
                }
                _ => {}
            },
            Event::Fault(error) => panic!("{error}"),
            _ => {}
        }
    }
    // Closing cancels the child's request too; the parent has already finished.
    drop(running);
    release.send(()).unwrap();
    parent.finish();
    child.finish();
}

/// Parent-only validation is a normal tool error, never a child launched under the wrong profile.
#[test]
fn denied_profile_is_a_tool_error() {
    for (profile, load, expected) in [(
        "blocked",
        None::<&str>,
        "profile \"blocked\" cannot be started here; the profiles are reviewer",
    )] {
        let root = tempdir();
        let parent = Peer::start(vec![
            agent(
                "send",
                json!({"name":"review","profile":profile,"prompt":"review","load":load}),
            ),
            response(&chat(None)),
        ]);
        let config = root.path().join("config.json");
        write(
            &config,
            json!({"profiles":{
                "parent": {
                    "model": {"id": "m", "provider": {"endpoint": parent.url, "wire": "chat_completions"}},
                    "shells": default_shell(sh()),
                    "agents": ["reviewer"],
                },
                "reviewer": profile_wire("m", "http://127.0.0.1:1", "chat_completions"),
                "blocked": profile_wire("m", "http://127.0.0.1:1", "chat_completions"),
            }}),
        );
        let running = Running::new(root.path(), &config);
        let events = running.prompt();
        loop {
            if let Event::Record { record, .. } = events.recv_timeout(lh_testkit::HANG).unwrap()
                && matches!(*record, Record::Done(_))
            {
                break;
            }
        }
        drop(running);
        let requests = parent.finish();
        assert!(
            body(&requests[1])["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message["role"] == "tool"
                    && message["content"].as_str().unwrap().contains(expected))
        );
        assert!(!root.path().join("parent/agents/review").exists());
    }
}

/// A shell store in the same batch resolves into a child's prompt without reading the log.
#[test]
fn addressed_agent_load_is_appended_to_the_child_prompt() {
    let root = tempdir();
    let calls = json!([
        {"index":0,"id":"notes","type":"function","function":{"name":"shell","arguments":json!({"command":"printf 'loaded notes'","store":"notes"}).to_string()}},
        {"index":1,"id":"send","type":"function","function":{"name":"agent","arguments":json!({"name":"review","profile":"reviewer","prompt":"review it","load":"notes"}).to_string()}},
        {"index":2,"id":"wait","type":"function","function":{"name":"agent","arguments":json!({"wait":["review"]}).to_string()}}
    ]);
    let parent = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
    let child = Peer::start(vec![response(&chat(None))]);
    let config = root.path().join("config.json");
    write(
        &config,
        json!({"profiles":{
            "parent": {
                "model": {"id": "m", "provider": {"endpoint": parent.url, "wire": "chat_completions"}},
                "shells": default_shell(sh()),
                "agents": ["reviewer"],
            },
            "reviewer": profile_wire("m", &child.url, "chat_completions"),
        }}),
    );
    let running = Running::new(root.path(), &config);
    let events = running.prompt();
    loop {
        if let Event::Record { record, .. } = events.recv_timeout(lh_testkit::HANG).unwrap()
            && let Record::Done(done) = record.as_ref()
        {
            assert_eq!(done.outcome, Outcome::Completed);
            break;
        }
    }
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

/// Both loaded sends and direct registry requests refuse prompts past the same text budget.
#[test]
fn oversized_agent_prompt_is_a_clear_error_and_never_starts_a_child() {
    use lh_core::{conversation::PROMPT_LIMIT, record::Dispatch};
    use lh_daemon::registry::agents::Ask;

    let root = tempdir();
    let command = format!("head -c {PROMPT_LIMIT} /dev/zero | tr '\\000' x");
    let calls = json!([
        {"index":0,"id":"notes","type":"function","function":{"name":"shell","arguments":json!({"command":command,"store":"notes"}).to_string()}},
        {"index":1,"id":"send","type":"function","function":{"name":"agent","arguments":json!({"name":"review","profile":"reviewer","prompt":"review","load":"notes"}).to_string()}}
    ]);
    let parent = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
    let config = root.path().join("config.json");
    write(
        &config,
        json!({"profiles":{
            "parent": {
                "model": {"id": "m", "provider": {"endpoint": parent.url, "wire": "chat_completions"}},
                "shells": default_shell(sh()),
                "agents": ["reviewer"],
            },
            "reviewer": profile_wire("m", "http://127.0.0.1:1", "chat_completions"),
        }}),
    );
    let running = Running::new(root.path(), &config);
    let events = running.prompt();
    loop {
        if let Event::Record { record, .. } = events.recv_timeout(lh_testkit::HANG).unwrap()
            && matches!(*record, Record::Done(_))
        {
            break;
        }
    }
    let (reply, answer) = mpsc::channel();
    running
        .inbox
        .send(Post::Agent {
            parent: "parent".into(),
            call: "too-large".into(),
            ask: Ask::Send {
                name: "review".into(),
                profile: "reviewer".into(),
                prompt: "x".repeat(PROMPT_LIMIT + 1),
                directory: "/".into(),
                dispatch: Dispatch {
                    turn: 1,
                    tool_call_id: "too-large".into(),
                    parent_bytes: 100,
                },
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
            reply: Box::new(move |text| {
                let _ = reply.send(text);
                true
            }),
        })
        .unwrap();
    let error = answer.recv_timeout(lh_testkit::HANG).unwrap().unwrap_err();
    assert!(error.contains("must be text of at most 256 KiB"), "{error}");
    drop(running);
    let requests = parent.finish();
    assert!(
        body(&requests[1])["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "tool"
                && message["content"]
                    .as_str()
                    .unwrap()
                    .contains("load \"notes\" makes the prompt over 256 KiB"))
    );
    assert!(!root.path().join("parent/agents/review").exists());
}

/// The profile of a session that never asks its provider anything: its
/// shells, and where they run, are all these tests read.
fn shells_only(config: &Path, shells: Value) {
    write(
        config,
        json!({"profiles": {"parent": {
            "model": {"id": "m", "provider": {"endpoint": "http://127.0.0.1:1", "wire": "chat_completions"}},
            "shells": shells,
        }}}),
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

/// An oversized unstored child answer is middle-cut under its status header and loadable by ordinal.
#[test]
fn oversized_unstored_child_answer_is_middle_cut_and_loadable_by_number() {
    let root = tempdir();
    let mut big = String::from("START_MARKER\n");
    for i in 0..400 {
        big.push_str(&format!(
            "café 🚀 line {i:04}: résumé naïve über 0123456789abcdef0123456789abcdef\n"
        ));
    }
    big.push_str("MIDDLE_MARKER\n");
    for i in 400..800 {
        big.push_str(&format!(
            "café 🚀 line {i:04}: résumé naïve über 0123456789abcdef0123456789abcdef\n"
        ));
    }
    big.push_str("END_MARKER\n");
    assert!(big.len() > lh_core::argv::SHELL_OUTPUT_BYTES as usize);

    let parent = Peer::start(vec![
        agent(
            "send",
            json!({"name":"review","profile":"reviewer","prompt":"review it"}),
        ),
        agent("wait", json!({"wait":["review"]})),
        response(&chat(Some(json!([{
            "index": 0,
            "id": "loaded",
            "type": "function",
            "function": {
                "name": "shell",
                "arguments": json!({"command": "grep -c MIDDLE_MARKER", "load": "1"}).to_string()
            }
        }])))),
        response(&chat(None)),
    ]);
    let answer =
        events(&[json!({"choices":[{"index":0,"delta":{"content":big},"finish_reason":"stop"}]})])
            + "data: [DONE]\n\n";
    let child = Peer::start(vec![response(&answer)]);
    let config = root.path().join("config.json");
    write(
        &config,
        json!({"profiles":{
            "parent": {
                "model": {"id": "parent-model", "provider": {"endpoint": parent.url, "wire": "chat_completions"}},
                "shells": default_shell(sh()),
                "agents": ["reviewer"],
            },
            "reviewer": {
                "model": {"id": "child-model", "provider": {"endpoint": child.url, "wire": "chat_completions"}},
                "shells": [shell_entry("box", sh())],
            },
        }}),
    );
    let running = Running::new(root.path(), &config);
    let events = running.prompt();
    loop {
        match events
            .recv_timeout(lh_testkit::HANG)
            .expect("parent did not finish")
        {
            Event::Record { record, .. } => {
                if let Record::Done(done) = record.as_ref() {
                    assert_eq!(done.outcome, Outcome::Completed);
                    break;
                }
            }
            Event::Fault(error) => panic!("{error}"),
            _ => {}
        }
    }
    drop(running);
    let requests = parent.finish();
    let messages = body(&requests[3])["messages"].as_array().unwrap().clone();

    let wait_content = messages
        .iter()
        .find(|message| message["tool_call_id"] == "wait")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(wait_content.starts_with("review (reviewer): done · 1 turn\n"));
    assert!(wait_content.contains("START_MARKER"));
    assert!(wait_content.contains("END_MARKER"));
    assert!(!wait_content.contains("MIDDLE_MARKER"));
    assert!(wait_content.contains("omitted; \"1\" holds the whole output"));
    assert!(!wait_content.contains('\u{FFFD}'));

    let loaded_content = messages
        .iter()
        .find(|message| message["tool_call_id"] == "loaded")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(loaded_content.contains("\n1\n"));

    let parent_records = lh_testkit::records(&root.path().join("parent/log.jsonl"));
    let wait_record = parent_records
        .iter()
        .find(|record| record["message"]["tool_call_id"] == "wait")
        .unwrap();
    let value: lh_core::value::Ref =
        serde_json::from_value(wait_record["message"]["result"]["value"].clone()).unwrap();
    let objects = lh_host::objects::Objects::open(&root.path().join("parent")).unwrap();
    assert_eq!(
        std::fs::read_to_string(objects.path(&value.id)).unwrap(),
        big
    );
    assert_eq!(child.finish().len(), 1);
}

/// Multi-child wait stores each newly-given idle child answer as `{number}/{child}` parts,
/// bounds oversized bodies with `{number}/{child}`, and suppresses parts when already given.
#[test]
fn multi_child_wait_exposes_parts_and_respects_known_given() {
    use std::io::Write;

    let root = tempdir();
    let mut big_beta = String::from("BETA_START\n");
    for i in 0..800 {
        big_beta.push_str(&format!(
            "beta line {i:04}: 0123456789abcdef0123456789abcdef0123456789abcdef\n"
        ));
    }
    big_beta.push_str("BETA_END\n");
    assert!(big_beta.len() > lh_core::argv::SHELL_OUTPUT_BYTES as usize);

    let (both_done_tx, both_done_rx) = mpsc::channel();
    let replies = [
        agent(
            "send_a",
            json!({"name":"alpha","profile":"a_prof","prompt":"check alpha"}),
        ),
        agent(
            "send_b",
            json!({"name":"beta","profile":"b_prof","prompt":"check beta"}),
        ),
        agent("wait_both", json!({"wait":["alpha","beta"]})),
        response(&chat(Some(json!([{
            "index": 0,
            "id": "load_a",
            "type": "function",
            "function": {
                "name": "shell",
                "arguments": json!({"command": "cat", "load": "2/alpha"}).to_string()
            }
        }])))),
        response(&chat(Some(json!([{
            "index": 0,
            "id": "load_b",
            "type": "function",
            "function": {
                "name": "shell",
                "arguments": json!({"command": "grep -c BETA_END", "load": "2/beta"}).to_string()
            }
        }])))),
        agent("wait_again", json!({"wait":["alpha","beta"]})),
        agent("stop_idle", json!({"name":"alpha","stop":true})),
        response(&chat(None)),
    ];
    let parent = Peer::serve(replies.len(), move |n, stream| {
        if n == 2 {
            both_done_rx.recv_timeout(lh_testkit::HANG).unwrap();
        }
        stream.write_all(&replies[n]).unwrap();
    });

    let alpha_answer = events(&[
        json!({"choices":[{"index":0,"delta":{"content":"alpha exact answer"},"finish_reason":"stop"}]}),
    ]) + "data: [DONE]\n\n";
    let beta_answer = events(&[
        json!({"choices":[{"index":0,"delta":{"content":big_beta},"finish_reason":"stop"}]}),
    ]) + "data: [DONE]\n\n";
    let alpha_peer = Peer::start(vec![response(&alpha_answer)]);
    let beta_peer = Peer::start(vec![response(&beta_answer)]);
    let config = root.path().join("config.json");
    write(
        &config,
        json!({"profiles":{
            "parent": {
                "model": {"id": "parent-model", "provider": {"endpoint": parent.url, "wire": "chat_completions"}},
                "shells": default_shell(sh()),
                "agents": ["a_prof", "b_prof"],
            },
            "a_prof": {
                "model": {"id": "child-model", "provider": {"endpoint": alpha_peer.url, "wire": "chat_completions"}},
                "shells": [shell_entry("box", sh())],
            },
            "b_prof": {
                "model": {"id": "child-model", "provider": {"endpoint": beta_peer.url, "wire": "chat_completions"}},
                "shells": [shell_entry("box", sh())],
            },
        }}),
    );

    let running = Running::new(root.path(), &config);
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
    running.inbox.send(Post::Watch(watch.into())).unwrap();

    let events = running.prompt();
    loop {
        match events
            .recv_timeout(lh_testkit::HANG)
            .expect("parent did not finish")
        {
            Event::Record { record, .. } => {
                if let Record::Done(done) = record.as_ref() {
                    assert_eq!(done.outcome, Outcome::Completed);
                    break;
                }
            }
            Event::Fault(error) => panic!("{error}"),
            _ => {}
        }
    }
    drop(running);
    let requests = parent.finish();
    let messages = body(requests.last().unwrap())["messages"]
        .as_array()
        .unwrap()
        .clone();

    let wait_both = messages
        .iter()
        .find(|message| message["tool_call_id"] == "wait_both")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(wait_both.contains("alpha (a_prof): done · 1 turn\nalpha exact answer"));
    assert!(wait_both.contains("beta (b_prof): done · 1 turn\nBETA_START"));
    assert!(wait_both.contains("omitted; \"2/beta\" holds the whole output"));

    let load_a = messages
        .iter()
        .find(|message| message["tool_call_id"] == "load_a")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(load_a.contains("alpha exact answer"));

    let load_b = messages
        .iter()
        .find(|message| message["tool_call_id"] == "load_b")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(load_b.contains("\n1\n"));

    let wait_again = messages
        .iter()
        .find(|message| message["tool_call_id"] == "wait_again")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(wait_again.contains("answer given before; {\"wait\": [\"alpha\"]} repeats it"));
    assert!(wait_again.contains("answer given before; {\"wait\": [\"beta\"]} repeats it"));

    let stop_idle = messages
        .iter()
        .find(|message| message["tool_call_id"] == "stop_idle")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(stop_idle.contains("alpha is idle: nothing to stop"));

    let parent_records = lh_testkit::records(&root.path().join("parent/log.jsonl"));
    let wait_both_rec = parent_records
        .iter()
        .find(|record| record["message"]["tool_call_id"] == "wait_both")
        .unwrap();
    assert!(wait_both_rec["message"]["result"]["value"].is_null());
    let parts = wait_both_rec["message"]["result"]["parts"]
        .as_array()
        .unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["name"], "alpha");
    assert_eq!(parts[1]["name"], "beta");
    let expected_bytes = "alpha exact answer".len() + big_beta.len();
    assert_eq!(
        wait_both_rec["message"]["result"]["output_bytes"].as_u64(),
        Some(expected_bytes as u64)
    );

    let wait_again_rec = parent_records
        .iter()
        .find(|record| record["message"]["tool_call_id"] == "wait_again")
        .unwrap();
    assert!(wait_again_rec["message"]["result"]["value"].is_null());
    assert!(
        wait_again_rec["message"]["result"]["parts"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );

    let stop_rec = parent_records
        .iter()
        .find(|record| record["message"]["tool_call_id"] == "stop_idle")
        .unwrap();
    assert!(stop_rec["message"]["result"]["value"].is_null());
    assert!(
        stop_rec["message"]["result"]["parts"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    assert_eq!(alpha_peer.finish().len(), 1);
    assert_eq!(beta_peer.finish().len(), 1);
}

/// `wait { store }` on an oversized child answer omits the body, prints cut-load guidance,
/// and stores the exact bytes on disk for `load`.
#[test]
fn wait_store_on_oversized_child_answer_shows_cut_guidance_and_stores_exact_bytes() {
    let root = tempdir();
    let mut big = String::from("OVERSIZED_STORE_START\n");
    for i in 0..800 {
        big.push_str(&format!(
            "café 🚀 stored line {i:04}: 0123456789abcdef0123456789abcdef\n"
        ));
    }
    big.push_str("OVERSIZED_STORE_END\n");
    assert!(big.len() > lh_core::argv::SHELL_OUTPUT_BYTES as usize);

    let parent = Peer::start(vec![
        agent(
            "send",
            json!({"name":"review","profile":"reviewer","prompt":"review it"}),
        ),
        agent("wait", json!({"wait":["review"],"store":"big"})),
        response(&chat(Some(json!([{
            "index": 0,
            "id": "loaded",
            "type": "function",
            "function": {
                "name": "shell",
                "arguments": json!({"command": "grep -c OVERSIZED_STORE_END", "load": "big"}).to_string()
            }
        }])))),
        response(&chat(None)),
    ]);
    let answer =
        events(&[json!({"choices":[{"index":0,"delta":{"content":big},"finish_reason":"stop"}]})])
            + "data: [DONE]\n\n";
    let child = Peer::start(vec![response(&answer)]);
    let config = root.path().join("config.json");
    write(
        &config,
        json!({"profiles":{
            "parent": {
                "model": {"id": "parent-model", "provider": {"endpoint": parent.url, "wire": "chat_completions"}},
                "shells": default_shell(sh()),
                "agents": ["reviewer"],
            },
            "reviewer": profile_wire("child-model", &child.url, "chat_completions"),
        }}),
    );
    let running = Running::new(root.path(), &config);
    let events = running.prompt();
    loop {
        match events
            .recv_timeout(lh_testkit::HANG)
            .expect("parent did not finish")
        {
            Event::Record { record, .. } => {
                if let Record::Done(done) = record.as_ref() {
                    assert_eq!(done.outcome, Outcome::Completed);
                    break;
                }
            }
            Event::Fault(error) => panic!("{error}"),
            _ => {}
        }
    }
    drop(running);
    let requests = parent.finish();
    let messages = body(&requests[3])["messages"].as_array().unwrap().clone();

    let wait_content = messages
        .iter()
        .find(|message| message["tool_call_id"] == "wait")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(wait_content.starts_with("review (reviewer): done · 1 turn\n"));
    assert!(wait_content.contains("stored as \"big\":"));
    assert!(wait_content.contains("a load without a command shows it cut:"));
    assert!(!wait_content.contains("OVERSIZED_STORE_START"));
    assert!(!wait_content.contains("OVERSIZED_STORE_END"));

    let loaded_content = messages
        .iter()
        .find(|message| message["tool_call_id"] == "loaded")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(loaded_content.contains("\n1\n"));

    let parent_records = lh_testkit::records(&root.path().join("parent/log.jsonl"));
    let wait_record = parent_records
        .iter()
        .find(|record| record["message"]["tool_call_id"] == "wait")
        .unwrap();
    assert_eq!(wait_record["message"]["result"]["bound"], "big");
    let value: lh_core::value::Ref =
        serde_json::from_value(wait_record["message"]["result"]["value"].clone()).unwrap();
    let objects = lh_host::objects::Objects::open(&root.path().join("parent")).unwrap();
    assert_eq!(
        std::fs::read_to_string(objects.path(&value.id)).unwrap(),
        big
    );
    assert_eq!(child.finish().len(), 1);
}

/// `wait { store, timeout: 0 }` on a still-running child produces no value or binding,
/// and a subsequent `load` of that store name in the same reply is refused.
#[test]
fn wait_store_without_value_leaves_name_unbound_and_refuses_later_load() {
    use std::io::Write;

    let root = tempdir();
    let (started, connected) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let child_reply = response(
        &(events(&[
            json!({"choices":[{"index":0,"delta":{"content":"late answer"},"finish_reason":"stop"}]}),
        ]) + "data: [DONE]\n\n"),
    );
    let child = Peer::serve(1, move |_, stream| {
        started.send(()).unwrap();
        held.recv_timeout(lh_testkit::HANG).unwrap();
        let _ = stream.write_all(&child_reply);
    });

    let parent = Peer::start(vec![
        agent(
            "send",
            json!({"name":"review","profile":"reviewer","prompt":"work"}),
        ),
        response(&chat(Some(json!([
            {
                "index": 0,
                "id": "wait_now",
                "type": "function",
                "function": {
                    "name": "agent",
                    "arguments": json!({"wait": ["review"], "timeout": 0, "store": "pending"}).to_string()
                }
            },
            {
                "index": 1,
                "id": "load_pending",
                "type": "function",
                "function": {
                    "name": "shell",
                    "arguments": json!({"command": "cat", "load": "pending"}).to_string()
                }
            }
        ])))),
        agent("stop_child", json!({"name":"review","stop":true})),
        response(&chat(None)),
    ]);
    let config = root.path().join("config.json");
    write(
        &config,
        json!({"profiles":{
            "parent": {
                "model": {"id": "parent-model", "provider": {"endpoint": parent.url, "wire": "chat_completions"}},
                "shells": default_shell(sh()),
                "agents": ["reviewer"],
            },
            "reviewer": profile_wire("child-model", &child.url, "chat_completions"),
        }}),
    );
    let running = Running::new(root.path(), &config);
    let events = running.prompt();
    connected.recv_timeout(lh_testkit::HANG).unwrap();

    let mut released = false;
    loop {
        match events
            .recv_timeout(lh_testkit::HANG)
            .expect("parent did not finish")
        {
            Event::Record { record, .. } => match record.as_ref() {
                Record::Message { message, .. }
                    if !released && message.tool_call_id.as_deref() == Some("stop_child") =>
                {
                    let _ = release.send(());
                    released = true;
                }
                Record::Done(done) => {
                    assert_eq!(done.outcome, Outcome::Completed);
                    break;
                }
                _ => {}
            },
            Event::Fault(error) => panic!("{error}"),
            _ => {}
        }
    }
    if !released {
        let _ = release.send(());
    }
    drop(running);
    let _ = parent.finish();

    let parent_records = lh_testkit::records(&root.path().join("parent/log.jsonl"));
    let wait_rec = parent_records
        .iter()
        .find(|record| record["message"]["tool_call_id"] == "wait_now")
        .unwrap();
    assert!(wait_rec["message"]["result"]["value"].is_null());
    assert!(wait_rec["message"]["result"]["bound"].is_null());
    let wait_content = wait_rec["message"]["content"].as_str().unwrap();
    assert!(wait_content.contains("review (reviewer): running"));
    assert!(!wait_content.contains("stored as"));

    let load_rec = parent_records
        .iter()
        .find(|record| record["message"]["tool_call_id"] == "load_pending")
        .unwrap();
    assert_eq!(load_rec["message"]["result"]["status"], "skipped");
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
    let beta_reply = response(
        &(events(&[
            json!({"choices":[{"index":0,"delta":{"content":"beta late"},"finish_reason":"stop"}]}),
        ]) + "data: [DONE]\n\n"),
    );
    let beta_peer = Peer::serve(1, move |_, stream| {
        beta_started.send(()).unwrap();
        beta_held.recv_timeout(lh_testkit::HANG).unwrap();
        let _ = stream.write_all(&beta_reply);
    });

    let alpha_answer = events(&[
        json!({"choices":[{"index":0,"delta":{"content":"alpha done first"},"finish_reason":"stop"}]}),
    ]) + "data: [DONE]\n\n";
    let alpha_peer = Peer::start(vec![response(&alpha_answer)]);

    let replies = [
        agent(
            "send_a",
            json!({"name":"alpha","profile":"a_prof","prompt":"go alpha"}),
        ),
        agent(
            "send_b",
            json!({"name":"beta","profile":"b_prof","prompt":"go beta"}),
        ),
        agent("wait_one", json!({"wait":["alpha","beta"]})),
        response(&chat(Some(json!([{
            "index": 0,
            "id": "load_a",
            "type": "function",
            "function": {
                "name": "shell",
                "arguments": json!({"command": "cat", "load": "2/alpha"}).to_string()
            }
        }])))),
        agent("stop_b", json!({"name":"beta","stop":true})),
        response(&chat(None)),
    ];
    let parent = Peer::serve(replies.len(), move |n, stream| {
        if n == 2 {
            beta_connected.recv_timeout(lh_testkit::HANG).unwrap();
        }
        stream.write_all(&replies[n]).unwrap();
    });

    let config = root.path().join("config.json");
    write(
        &config,
        json!({"profiles":{
            "parent": {
                "model": {"id": "parent-model", "provider": {"endpoint": parent.url, "wire": "chat_completions"}},
                "shells": default_shell(sh()),
                "agents": ["a_prof", "b_prof"],
            },
            "a_prof": profile_wire("child-model", &alpha_peer.url, "chat_completions"),
            "b_prof": profile_wire("child-model", &beta_peer.url, "chat_completions"),
        }}),
    );

    let running = Running::new(root.path(), &config);
    let events = running.prompt();
    let mut released = false;
    loop {
        match events
            .recv_timeout(lh_testkit::HANG)
            .expect("parent did not finish")
        {
            Event::Record { record, .. } => match record.as_ref() {
                Record::Message { message, .. }
                    if !released && message.tool_call_id.as_deref() == Some("stop_b") =>
                {
                    let _ = release_beta.send(());
                    released = true;
                }
                Record::Done(done) => {
                    assert_eq!(done.outcome, Outcome::Completed);
                    break;
                }
                _ => {}
            },
            Event::Fault(error) => panic!("{error}"),
            _ => {}
        }
    }
    if !released {
        let _ = release_beta.send(());
    }
    drop(running);
    let requests = parent.finish();
    let messages = body(requests.last().unwrap())["messages"]
        .as_array()
        .unwrap()
        .clone();

    let wait_one = messages
        .iter()
        .find(|message| message["tool_call_id"] == "wait_one")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(wait_one.starts_with(
        "alpha is done; the others still run: {\"wait\": [\"beta\"]} waits for them\n\n"
    ));
    assert!(wait_one.contains("alpha (a_prof): done · 1 turn\nalpha done first"));
    assert!(wait_one.contains("beta (b_prof): running"));

    let load_a = messages
        .iter()
        .find(|message| message["tool_call_id"] == "load_a")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(load_a.contains("alpha done first"));

    let parent_records = lh_testkit::records(&root.path().join("parent/log.jsonl"));
    let wait_rec = parent_records
        .iter()
        .find(|record| record["message"]["tool_call_id"] == "wait_one")
        .unwrap();
    assert!(wait_rec["message"]["result"]["value"].is_null());
    let parts = wait_rec["message"]["result"]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0]["name"], "alpha");
    assert_eq!(
        wait_rec["message"]["result"]["output_bytes"].as_u64(),
        Some("alpha done first".len() as u64)
    );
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
            taken: sender.into(),
        });

        taken.recv_timeout(lh_testkit::HANG).unwrap()
    }
}

fn wait_completed(events: &Receiver<Event>) {
    loop {
        match events
            .recv_timeout(lh_testkit::HANG)
            .expect("session did not finish")
        {
            Event::Record { record, .. } => {
                if let Record::Done(done) = record.as_ref() {
                    assert_eq!(done.outcome, Outcome::Completed);
                    return;
                }
            }
            Event::Fault(error) => panic!("{error}"),
            _ => {}
        }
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
            "parent": {
                "model": {"id": "model-v1", "provider": {"endpoint": peer.url, "wire": "chat_completions"}},
                "rules": [rules.to_str().unwrap()],
            }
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
            "parent": {
                "model": {"id": "model-v2-updated", "provider": {"endpoint": peer.url, "wire": "chat_completions"}},
                "rules": [rules.to_str().unwrap()],
            }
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

/// Editing theme, keys, or an unrelated profile is a no-op for a live idle
/// session, writing zero duplicate `Record::Frame` entries.
#[test]
fn editing_unrelated_profile_or_theme_is_a_noop_without_frame_churn() {
    let root = tempdir();
    let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    let config = root.path().join("config.yaml");
    let yaml = |theme: &str, keys: &str, other_model: &str| {
        format!(
            "theme: {theme}
{keys}provider:
  endpoint: {}
  wire: chat_completions
  allow_http: true
parent_model:
  provider: provider
  id: model-stable
other_model:
  provider: provider
  id: {other_model}
profiles:
  parent:
    model: parent_model
  other:
    model: other_model
",
            peer.url
        )
    };
    fs::write(&config, yaml("dark", "", "other-v1")).unwrap();

    let running = Running::new(root.path(), &config);
    let events = running.begin(Vec::new(), None);
    assert_eq!(running.submit_prompt(1, "hello"), Ok(()));
    wait_completed(&events);

    // Edit theme, keys, and the unrelated profile without changing `parent`.
    fs::write(
        &config,
        yaml(
            "light",
            "keys:
  ctrl+n: new
",
            "other-v2-changed",
        ),
    )
    .unwrap();

    assert_eq!(running.submit_prompt(2, "still stable"), Ok(()));
    wait_completed(&events);
    drop(running);

    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(body(&requests[0])["model"], "model-stable");
    assert_eq!(body(&requests[1])["model"], "model-stable");

    let records = lh_testkit::records(&root.path().join("parent/log.jsonl"));
    let frames = records.iter().filter(|r| r["type"] == "frame").count();
    let settings = records.iter().filter(|r| r["type"] == "settings").count();
    assert_eq!(frames, 1);
    assert_eq!(settings, 1);
}

/// Child sessions are carved out of their parent and skip config-freshness
/// reloads even when their profile is edited on disk.
#[test]
fn editing_config_does_not_affect_child_sessions() {
    let root = tempdir();
    let parent_peer = Peer::start(vec![
        agent(
            "send_1",
            json!({"name": "review", "profile": "reviewer", "prompt": "first review"}),
        ),
        agent("wait_1", json!({"wait": ["review"]})),
        response(&chat(None)),
        agent(
            "send_2",
            json!({"name": "review", "prompt": "second review"}),
        ),
        agent("wait_2", json!({"wait": ["review"]})),
        response(&chat(None)),
    ]);
    let child_peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    let config = root.path().join("config.yaml");
    write(
        &config,
        json!({"profiles": {
            "parent": {
                "model": {"id": "parent-model", "provider": {"endpoint": parent_peer.url, "wire": "chat_completions"}},
                "agents": ["reviewer"],
            },
            "reviewer": profile_wire("child-v1", &child_peer.url, "chat_completions"),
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
            "parent": {
                "model": {"id": "parent-model", "provider": {"endpoint": parent_peer.url, "wire": "chat_completions"}},
                "agents": ["reviewer"],
            },
            "reviewer": profile_wire("child-v2-edited", &child_peer.url, "chat_completions"),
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
            "parent": profile_wire("model-v1", &peer.url, "chat_completions"),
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
            "parent": profile_wire("model-recovered", &peer.url, "chat_completions"),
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

/// Launch-time `--effort` and `--model` overrides survive both unrelated edits
/// (with zero frame churn) and repeated consecutive profile edits.
#[test]
fn effort_and_model_overrides_survive_repeated_config_refreshes() {
    let root = tempdir();
    let peer = Peer::start(vec![
        response(&chat(None)),
        response(&chat(None)),
        response(&chat(None)),
        response(&chat(None)),
    ]);
    let rules = root.path().join("rules.md");
    let config = root.path().join("config.yaml");
    fs::write(&rules, "rules v1").unwrap();
    let yaml = |theme: &str| {
        format!(
            "theme: {theme}
provider:
  endpoint: {}
  wire: chat_completions
  allow_http: true
model:
  provider: provider
  id: default-model
profiles:
  parent:
    model: model
    effort: low
    rules: [{}]
",
            peer.url,
            rules.display()
        )
    };
    fs::write(&config, yaml("dark")).unwrap();

    let running = Running::with_options(
        root.path(),
        &config,
        Options {
            model: Some("override-model".into()),
            effort: Some(lh_core::model::Effort::High),
            auto: true,
            ..Options::default()
        },
    );
    let events = running.begin(Vec::new(), None);
    assert_eq!(running.submit_prompt(1, "turn 1"), Ok(()));
    wait_completed(&events);

    // Edit 1: unrelated theme change must be a no-op with zero extra frames.
    fs::write(&config, yaml("light")).unwrap();
    assert_eq!(running.submit_prompt(2, "turn 2"), Ok(()));
    wait_completed(&events);

    // Edit 2: rules change takes effect while preserving `--model` and `--effort`.
    fs::write(&rules, "rules v2").unwrap();
    assert_eq!(running.submit_prompt(3, "turn 3"), Ok(()));
    wait_completed(&events);

    // Edit 3: second consecutive rules change must still preserve `--effort` and `--model`.
    fs::write(&rules, "rules v3").unwrap();
    assert_eq!(running.submit_prompt(4, "turn 4"), Ok(()));
    wait_completed(&events);
    drop(running);

    let requests = peer.finish();
    assert_eq!(requests.len(), 4);
    for req in &requests {
        let b = body(req);
        assert_eq!(b["model"], "override-model");
        assert_eq!(b["reasoning_effort"], "high");
    }
    assert_eq!(body(&requests[0])["messages"][0]["content"], "rules v1");
    assert_eq!(body(&requests[1])["messages"][0]["content"], "rules v1");
    assert_eq!(body(&requests[2])["messages"][0]["content"], "rules v2");
    assert_eq!(body(&requests[3])["messages"][0]["content"], "rules v3");

    let records = lh_testkit::records(&root.path().join("parent/log.jsonl"));
    let frames = records.iter().filter(|r| r["type"] == "frame").count();
    // Initial frame + rules v2 + rules v3 (no frame written for theme edit).
    assert_eq!(frames, 3);
}

/// In-session `/effort` and `--shell` overrides survive two consecutive config
/// refreshes without being clobbered.
#[test]
fn in_session_effort_and_shell_overrides_survive_repeated_config_refreshes() {
    let root = tempdir();
    let work = root.path().join("work");
    fs::create_dir(&work).unwrap();
    let work_real = fs::canonicalize(&work).unwrap();
    let peer = Peer::start(vec![
        response(&chat(None)),
        response(&chat(None)),
        response(&chat(None)),
    ]);
    let rules = root.path().join("rules.md");
    let config = root.path().join("config.yaml");
    fs::write(&rules, "rules v1").unwrap();
    write(
        &config,
        json!({"profiles": {
            "parent": {
                "model": {"id": "model-v1", "provider": {"endpoint": peer.url, "wire": "chat_completions"}},
                "effort": "low",
                "shells": default_shell(sh()),
                "rules": [rules.to_str().unwrap()],
            }
        }}),
    );

    let running = Running::new(root.path(), &config);
    let events = running.begin(
        vec![(None, work.to_str().unwrap().into())],
        Some(root.path().into()),
    );
    assert_eq!(
        running.change(
            1,
            SettingsChange {
                effort: Some(Some(lh_core::model::Effort::High)),
                ..SettingsChange::default()
            }
        ),
        Ok(())
    );
    assert_eq!(running.submit_prompt(2, "turn 1"), Ok(()));
    wait_completed(&events);

    // Edit 1
    fs::write(&rules, "rules v2").unwrap();
    assert_eq!(running.submit_prompt(3, "turn 2"), Ok(()));
    wait_completed(&events);

    // Edit 2
    fs::write(&rules, "rules v3").unwrap();
    assert_eq!(running.submit_prompt(4, "turn 3"), Ok(()));
    wait_completed(&events);
    drop(running);

    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    for req in &requests {
        assert_eq!(body(req)["reasoning_effort"], "high");
    }

    let records = lh_testkit::records(&root.path().join("parent/log.jsonl"));
    // Shell override from session start stayed intact (no settings record overwrote it).
    let header_cwd = records[0]["shells"][0]["cwd"].as_str().unwrap();
    assert_eq!(Path::new(header_cwd), work_real);
    let shell_rewrites = records
        .iter()
        .filter(|r| r["type"] == "settings" && !r["shells"].is_null())
        .count();
    assert_eq!(shell_rewrites, 0);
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
            "parent": profile_wire("model-v1", &peer.url, "chat_completions"),
        }}),
    );

    let running = Running::new(root.path(), &config);
    let events = running.begin(Vec::new(), None);

    // Edit config while session is still an empty draft, then attempt Warm.
    write(
        &config,
        json!({"profiles": {
            "parent": profile_wire("model-v2", &peer.url, "chat_completions"),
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
            "parent": profile_wire("model-warmed", &peer.url, "chat_completions"),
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
        response(&chat(Some(json!([{
            "index": 0,
            "id": "call_1",
            "type": "function",
            "function": {
                "name": "shell",
                "arguments": json!({"command": "echo hi"}).to_string()
            }
        }])))),
        response(&chat(None)),
    ]);
    let config = root.path().join("config.yaml");
    write(
        &config,
        json!({"profiles": {
            "parent": {
                "model": {"id": "model-v1", "provider": {"endpoint": peer.url, "wire": "chat_completions"}},
                "shells": default_shell(sh()),
            }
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
            "parent": {
                "model": {"id": "model-v1", "provider": {"endpoint": peer.url, "wire": "chat_completions"}},
                "shells": default_shell(sh()),
                "policy": {"shell": "deny"},
            }
        }}),
    );
    assert_eq!(running.submit_prompt(2, "turn 2"), Ok(()));
    wait_completed(&events);
    drop(running);

    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    // The tool call in turn 2 must have been denied by the refreshed policy.
    let last_messages = body(&requests[2])["messages"].as_array().unwrap().clone();
    let tool_msg = last_messages
        .iter()
        .find(|m| m["tool_call_id"] == "call_1")
        .unwrap();
    assert!(
        tool_msg["content"].as_str().unwrap().contains("denied"),
        "expected denied tool result, got: {tool_msg}"
    );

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
            "parent": profile_wire("model-v1", &peer.url, "chat_completions"),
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
            "parent": profile_wire("model-v2-after-busy", &peer.url, "chat_completions"),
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
            "parent": {
                "model": {"id": "model-v1", "provider": {"endpoint": peer.url, "wire": "chat_completions"}},
                "effort": "low",
                "agents": ["worker"],
            },
            "worker": {
                "model": {"id": "worker-model", "provider": {"endpoint": peer.url, "wire": "chat_completions"}},
                "description": "Initial triage",
            }
        }}),
    );

    let running = Running::new(root.path(), &config);
    let events = running.begin(Vec::new(), None);
    assert_eq!(running.submit_prompt(1, "turn one"), Ok(()));
    wait_completed(&events);

    write(
        &config,
        json!({"profiles": {
            "parent": {
                "model": {"id": "model-v1", "provider": {"endpoint": peer.url, "wire": "chat_completions"}},
                "effort": "high",
                "agents": ["worker"],
            },
            "worker": {
                "model": {"id": "worker-model", "provider": {"endpoint": peer.url, "wire": "chat_completions"}},
                "description": "Updated deep analysis",
            }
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
