//! Resolved profiles become durable carved grants at the daemon boundary.
use lh_core::{grant::Grant, record::InputOrigin};
use lh_daemon::{
    actor::Mail,
    log, open,
    registry::{Birth, Host as RegistryHost, Post, Registry, Start},
    sessions::{Host, LIVE_BUDGET, Options},
};
use lh_host::{clock::Clock, config::Config, file::Directory};
use lh_session::{
    machine::{Input, settings::SettingsChange},
    protocol::Event,
    record::{Outcome, Record},
};
use lh_testkit::{Peer, chat, default_shell, profile, response, sh, tempdir, tool_call, write};
use serde_json::json;
use std::{
    io::Write,
    sync::{Arc, mpsc},
    thread,
};

fn grant(records: &[Record]) -> &Grant {
    records
        .iter()
        .find_map(|record| match record {
            Record::Grant(grant) => Some(grant.as_ref()),
            _ => None,
        })
        .unwrap()
}

/// A real parent delegates: the child's own profile decides its calls, its
/// servers and their tools, and the parent's profile decides none of them.
#[test]
fn child_authority() {
    let root = tempdir();
    let (release, waiting) = mpsc::channel();
    let parent = Peer::serve_seen(3, move |n, _, stream| {
        let reply = match n {
            0 => response(&chat(Some(json!([tool_call(
                0,
                "send",
                "agent",
                json!({"action": "send", "name":"child","profile":"child","prompt":"work"})
            )])))),
            1 => {
                let _ = release.send(());
                response(&chat(None))
            }
            _ => response(&chat(None)),
        };
        let _ = stream.write_all(&reply);
    });
    let child = Peer::serve_seen(2, move |n, _, stream| {
        let reply = match n {
            0 => {
                waiting.recv_timeout(lh_testkit::HANG).unwrap();
                response(&chat(Some(json!([
                    tool_call(
                        0,
                        "parent-denies",
                        "shell",
                        json!({"command":"parent-only"})
                    ),
                    tool_call(1, "child-denies", "shell", json!({"command":"child-only"})),
                    tool_call(
                        2,
                        "private-server",
                        "mcp",
                        json!({"server":"private","tool":"lookup","arguments":{}})
                    ),
                    tool_call(
                        3,
                        "hidden-tool",
                        "mcp",
                        json!({"server":"shared","tool":"delete","arguments":{}})
                    ),
                ]))))
            }
            _ => response(&chat(None)),
        };
        let _ = stream.write_all(&reply);
    });
    let path = root.path().join("config.json");
    let mut parent_profile = profile("p", &parent.url);
    parent_profile["shells"] = default_shell(sh());
    parent_profile["agents"] = json!(["child"]);
    parent_profile["max_running_agents"] = json!(2);
    parent_profile["mcp"] = json!([{"server": "servers/shared", "tools": ["get*"]}]);
    parent_profile["policy"] = json!({"agent": "allow", "shell": {"parent-only": "deny", "child-only": "allow"}, "mcp": "allow"});
    let mut child_profile = profile("c", &child.url);
    child_profile["shells"] = default_shell(sh());
    child_profile["max_running_agents"] = json!(64);
    child_profile["mcp"] = json!(["servers/shared", "servers/private"]);
    child_profile["policy"] =
        json!({"shell": {"parent-only": "allow", "child-only": "deny"}, "mcp": "allow"});
    write(
        &path,
        json!({
            "servers": {"shared": {"command": ["/bin/false"]}, "private": {"command": ["/bin/false"]}},
            "profiles": {
                "parent": parent_profile,
                "child": child_profile,
            }
        }),
    );
    let clock = Clock::test(None);
    let host = Host::new(&path, clock.clone());
    let (registry, mailbox) = Registry::new(root.path().into(), host, LIVE_BUDGET);
    let inbox = registry.inbox();
    let running = thread::spawn(move || registry.run(mailbox, || clock.moment()));
    let (reply, made) = mpsc::channel();
    inbox
        .send(Post::Create {
            tree: None,
            directory: None,
            id: Some("parent".into()),
            profile: "parent".into(),
            shells: Vec::new(),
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
    inbox
        .send(Post::Mail {
            id: "parent".into(),
            mail: Mail::Subscribe {
                after: None,
                view: view.into(),
            },
        })
        .unwrap();
    inbox
        .send(Post::Mail {
            id: "parent".into(),
            mail: Mail::Input(Input::Prompt {
                own: None,
                attended: false,
                client: "00000000000000aa".into(),
                key: 1,
                text: "delegate".into(),
                files: Vec::new(),
                origin: InputOrigin::View,
                grant: None,
            }),
        })
        .unwrap();
    let mut done = 0;
    loop {
        match events.recv_timeout(lh_testkit::HANG).unwrap() {
            Event::Record { record, .. } => {
                if let Record::Done(end) = record.as_ref() {
                    assert_eq!(end.outcome, Outcome::Completed);
                    done += 1;
                    if done == 2 {
                        break;
                    }
                }
            }
            Event::Fault(error) => panic!("{error}"),
            _ => {}
        }
    }
    inbox.send(Post::Close).unwrap();
    running.join().unwrap();

    let parent_dir = Directory::open(&root.path().join("parent")).unwrap();
    let child_dir = Directory::open(&parent_dir.path().join("agents/child")).unwrap();
    let parent_log = log::read(&parent_dir).unwrap();
    let child_log = log::read(&child_dir).unwrap();
    let own = grant(&child_log);
    assert_eq!(own.layers.len(), 2);
    assert_eq!(own.tree, grant(&parent_log).tree);
    assert_eq!(own.tree.running, 2);
    assert!(!own.tree.auto);
    assert!(own.own().servers.contains_key("private"));
    assert!(own.shows("private", None));
    assert_eq!(own.servers(), ["private", "shared"]);
    assert_eq!(
        child_log
            .iter()
            .filter(|record| matches!(record, Record::Grant(_)))
            .count(),
        1
    );

    // The child's own profile decides every call it makes: the parent's
    // deny of `parent-only` is the parent's own, and never reaches it.
    let decided = |id: &str| {
        child_log
            .iter()
            .find_map(|record| match record {
                Record::Policy(policy) if policy.tool_call_id == id => Some(policy),
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(decided("parent-denies").layer, 0);
    assert_eq!(
        decided("parent-denies").decision,
        Some(lh_core::policy::Action::Allow)
    );
    assert_eq!(decided("child-denies").layer, 0);
    assert_eq!(
        decided("child-denies").decision,
        Some(lh_core::policy::Action::Deny)
    );
    // `private` is in the child's own `mcp` list, so it is offered independently
    // of the parent's `mcp` list (not rejected as an unknown server).
    let private_call = child_log
        .iter()
        .find_map(|record| match record {
            Record::Message { message, .. }
                if message.tool_call_id.as_deref() == Some("private-server") =>
            {
                Some(message)
            }
            _ => None,
        })
        .unwrap();
    assert_ne!(
        private_call.result.as_ref().unwrap().reason,
        Some(lh_core::conversation::Skip::Invalid)
    );
    // `hidden-tool` is allowed by the child's own `servers/shared` grant,
    // independent of the parent's tool filter.
    let shared_call = child_log
        .iter()
        .find_map(|record| match record {
            Record::Message { message, .. }
                if message.tool_call_id.as_deref() == Some("hidden-tool") =>
            {
                Some(message)
            }
            _ => None,
        })
        .unwrap();
    assert_ne!(
        shared_call.result.as_ref().unwrap().reason,
        Some(lh_core::conversation::Skip::Invalid)
    );
    assert_eq!(parent.finish().len(), 3);
    assert_eq!(child.finish().len(), 2);
}

fn child_start(host: &mut Host, dir: &Directory, birth: Option<&Birth>) {
    let (registry, _posts) = mpsc::channel();
    let handle = host
        .start(Start {
            id: "parent/child",
            dir,
            birth,
            registry,
            watcher: Box::new(|report| assert!(report.fault.is_none())),
        })
        .unwrap();
    // A child is always sent something: the change writes its log.
    handle
        .send(Input::Settings {
            change: Box::new(SettingsChange {
                name: Some(Some("child".into())),
                ..SettingsChange::default()
            }),
        })
        .then_some(())
        .expect("the child took the change");
    handle
        .mail(Mail::Close)
        .unwrap_or_else(|_| panic!("actor closed early"));
}

#[test]
fn reopened_child_keeps_tree() {
    let root = tempdir();
    let path = root.path().join("config.json");
    let mut parent_profile = profile("m", "http://127.0.0.1:1");
    parent_profile["shells"] = default_shell(sh());
    parent_profile["agents"] = json!(["child"]);
    parent_profile["max_running_agents"] = json!(2);
    parent_profile["policy"] = json!({"agent": "allow"});
    let mut child_profile = profile("m", "http://127.0.0.1:1");
    child_profile["shells"] = default_shell(sh());
    child_profile["max_running_agents"] = json!(64);
    child_profile["policy"] = json!({"shell": "allow"});
    let mut settings = json!({"profiles": {
        "parent": parent_profile,
        "child": child_profile,
    }});
    write(&path, &settings);
    let clock = Clock::test(None);
    let mut config = Config::load(&path, Some("parent"), None).unwrap();
    config.auto = true;
    let (_, machine) = open::configured(&config, common::here(), "parent", &clock);
    let tree = machine.grant.tree;
    let birth = Birth {
        tree: None,
        directory: Some(root.path().into()),
        profile: "child".into(),
        grant: Some(Arc::new(machine.grant)),
        shells: Vec::new(),
        model: None,
        effort: None,
    };
    let child_dir = Directory::create(&root.path().join("child")).unwrap();
    let mut host = Host::new(&path, clock.clone());
    child_start(&mut host, &child_dir, Some(&birth));
    drop(host);
    let first = log::read(&child_dir).unwrap();
    assert_eq!(grant(&first).layers.len(), 2);
    assert_eq!(grant(&first).tree, tree);

    settings["profiles"]["parent"]["max_running_agents"] = json!(7);
    settings["profiles"]["parent"]["policy"] = json!({"shell":"deny"});
    settings["profiles"]["child"]["policy"] = json!({"shell":"deny"});
    write(&path, &settings);
    let mut host = Host::new(&path, clock).with_root(
        "parent".into(),
        Options {
            auto: false,
            attended: false,
            ..Options::default()
        },
    );
    child_start(&mut host, &child_dir, None);
    drop(host);
    let reopened = log::read(&child_dir).unwrap();
    let last = reopened
        .iter()
        .rev()
        .find_map(|record| match record {
            Record::Grant(grant) => Some(grant),
            _ => None,
        })
        .unwrap();
    assert_eq!(last.tree, tree);
    assert_eq!(last.layers[1], grant(&first).layers[1]);
    assert_ne!(last.own().policy, grant(&first).own().policy);
    assert_eq!(reopened.len(), first.len() + 1);
}

use super::common;

#[test]
fn unreadable_mount_never_freezes() {
    use lh_core::conversation::{Call, Message, Role, Skip};
    use lh_session::{
        fold::State,
        machine::{Effect, Machine},
    };

    let root = tempdir();
    let path = root.path().join("config.json");
    let mut parent = profile("m", "http://127.0.0.1:1");
    parent["shells"] = default_shell(sh());
    parent["mounts"] = json!({"readable": root.path()});
    parent["private_mounts"] = json!({"hidden": root.path()});
    write(&path, json!({"profiles": {"parent": parent}}));
    let mut config = Config::load(&path, Some("parent"), None).unwrap();
    config.auto = true;
    let (opening, config) = open::configured(&config, common::here(), "parent", &Clock::test(None));
    assert!(config.grant.own().mounts.contains("readable"));
    assert!(!config.grant.own().mounts.contains("hidden"));

    let (mut machine, mut effects) =
        Machine::new(config, State::replay(&opening).unwrap()).unwrap();
    effects.extend(machine.handle(
        Input::Prompt {
            own: None,
            attended: false,
            client: common::CLIENT.into(),
            key: 1,
            text: "read".into(),
            files: Vec::new(),
            origin: InputOrigin::View,
            grant: None,
        },
        common::now(0),
    ));
    let request = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request { id, .. } => Some(*id),
            _ => None,
        })
        .unwrap();
    let mut message = Message::text(Role::Assistant, String::new());
    message.tool_calls.push(Call::shell(
        "read".into(),
        json!({"read": "hidden/file"}).to_string(),
    ));
    effects.extend(machine.handle(
        Input::Replied {
            request,
            exchange: Box::new(common::said(message)),
        },
        common::now(1),
    ));

    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Freeze { .. } | Effect::Run(_)))
    );
    let refused = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Append(record) => match record.as_ref() {
                Record::Message { message, .. }
                    if message.tool_call_id.as_deref() == Some("read") =>
                {
                    Some(message)
                }
                _ => None,
            },
            _ => None,
        })
        .unwrap();
    assert_eq!(refused.result.as_ref().unwrap().reason, Some(Skip::Invalid));
    assert!(
        refused
            .content
            .as_deref()
            .unwrap()
            .contains("nothing is mounted as \"hidden\"")
    );
}
