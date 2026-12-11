//! A session's authority: the grant in the log, carving on a parent's
//! prompt, and the own layer that decides every call.
use super::common::*;
use lh_core::{
    conversation::{Call, Message, Role, Skip, ToolResult},
    grant::{Grant, Layer, Tree},
    policy::Action,
    record::{Dispatch, InputOrigin, PolicyRecord},
};
use lh_session::{
    fold::State,
    machine::{Config, Effect, Input, Machine, Ruling},
    record::Record,
};
use serde_json::{Value, json};

fn layer(value: Value) -> Layer {
    serde_json::from_value(value).unwrap()
}

/// The lead: it lets `git` through but no push, reaches `jira` to read,
/// reads `ROOT`, and may start `dev`.
fn lead() -> Grant {
    let tree = Tree {
        auto: false,
        running: 4,
        attended: true,
    };
    let own = layer(json!({
        "profile": "lead",
        "policy": {"shell": {"git .*": "allow", "git push.*": "deny"}, "agent": "allow"},
        "servers": {"jira": ["get_*"]},
        "mounts": ["ROOT"],
        "agents": ["dev"],
    }));

    Grant::root(tree, own)
}

/// What the profile `dev` asks for: more than the lead has.
fn dev() -> Layer {
    layer(json!({
        "profile": "dev",
        "policy": {"shell": "allow", "mcp": "allow", "agent": "allow"},
        "servers": {"jira": ["*"], "slack": ["*"]},
        "mounts": ["ROOT", "private"],
        "agents": ["dev", "ops"],
    }))
}

/// A `dev` session nobody has sent anything: its own layer alone.
fn child() -> Session {
    let config = Config {
        grant: Grant::root(Tree::default(), dev()),
        ..config(json!({}))
    };

    Session::new(config)
}

/// The lead sends the child a prompt, with the grant the lead has now.
fn sent(session: &mut Session, key: u64, grant: Option<Grant>) {
    let dispatch = Dispatch {
        turn: 1,
        tool_call_id: format!("send-{key}"),
        parent_bytes: key,
    };

    session.feed(Input::Prompt {
        own: None,
        attended: false,
        client: "0000000000000000".into(),
        key,
        text: "work".into(),
        files: Vec::new(),
        origin: InputOrigin::Parent { dispatch },
        grant: grant.map(Box::new),
    });
}

fn grants(session: &Session) -> Vec<&Grant> {
    let mut grants = Vec::new();

    for record in &session.log {
        if let Record::Grant(grant) = record {
            grants.push(grant.as_ref());
        }
    }
    grants
}

fn reply(session: &mut Session, calls: Vec<(&str, &str, Value)>) {
    let mut message = Message::text(Role::Assistant, String::new());
    message.tool_calls = (calls.into_iter())
        .map(|(id, tool, arguments)| {
            let mut call = Call::shell(id.into(), arguments.to_string());
            call.function.name = tool.into();

            call
        })
        .collect();

    session.reply(said(message));
}

fn result<'a>(session: &'a Session, id: &str) -> &'a ToolResult {
    let found = session.log.iter().find_map(|record| match record {
        Record::Message { message, .. } if message.tool_call_id.as_deref() == Some(id) => {
            message.result.as_ref()
        }
        _ => None,
    });

    found.expect("the call has a result")
}

fn policy<'a>(session: &'a Session, id: &str) -> Option<&'a PolicyRecord> {
    session.log.iter().find_map(|record| match record {
        Record::Policy(policy) if policy.tool_call_id == id => Some(policy),
        _ => None,
    })
}

#[test]
fn a_machine_writes_its_grant_first_and_again_only_when_it_changed() {
    let session = Session::new(config(json!({"shell": "allow"})));

    assert!(matches!(session.log[OPENING - 1], Record::Grant(_)));
    assert_eq!(grants(&session).len(), 1);

    // The same grant over the same log: nothing to write.
    let state = State::replay(&session.log).unwrap();
    let (_, first) = Machine::new(config(json!({"shell": "allow"})), state).unwrap();
    assert!(first.is_empty());

    // The person changed the profile's rules meanwhile: the log says from
    // where the new ones hold.
    let reopened = Session::resumed(config(json!({"shell": "deny"})), session.log.clone());
    let held = grants(&reopened);
    assert_eq!(held.len(), 2);
    assert_eq!(
        reopened.machine.state().grant().map(|g| &**g),
        Some(held[1])
    );

    // A grant that binds through no layer is nobody's.
    let state = State::replay(&session.log).unwrap();
    let empty = Config {
        grant: Grant {
            tree: Tree::default(),
            layers: Vec::new(),
        },
        ..config(json!({}))
    };
    assert!(Machine::new(empty, state).is_err());
}

#[test]
fn a_parents_prompt_carves_the_session_before_the_prompt_is_taken() {
    let mut session = child();
    sent(&mut session, 7, Some(lead()));

    // The grant is in the log before the prompt it came with.
    let kinds = session.kinds();
    assert_eq!(kinds[..2], ["grant", "input"]);

    let held = session.machine.state().grant().unwrap();
    let profiles: Vec<_> = held.layers.iter().map(|l| l.profile.as_str()).collect();
    assert_eq!(profiles, ["dev", "lead"]);
    assert_eq!(held.tree, lead().tree, "the tree's values are the root's");

    session.reply(answer("done"));

    // The next prompt brings the same grant: nothing is written for it.
    sent(&mut session, 8, Some(lead()));
    assert_eq!(grants(&session).len(), 2);
    session.reply(answer("done"));

    // The lead was narrowed meanwhile: the child's log says so, in the layer
    // that stands for the lead, and the child's own profile still decides
    // what it may do.
    let mut narrowed = lead();
    narrowed.layers[0].mounts.clear();
    sent(&mut session, 9, Some(narrowed));
    assert_eq!(grants(&session).len(), 3);
    let held = session.machine.state().grant().unwrap();
    assert!(
        held.layers[1].mounts.is_empty(),
        "the lead's own is as it is"
    );
    assert_eq!(held.mounts(), ["ROOT", "private"], "the child's own is");
    assert!(held.reads("ROOT") && held.reads("private"));
    assert!(held.shows("slack", None));
    assert_eq!(held.profiles(), ["dev", "ops"]);
    session.reply(answer("done"));

    // The person's own prompt to the child changes nothing.
    session.prompt("and this");
    assert_eq!(grants(&session).len(), 3);
}

#[test]
fn a_prompt_that_cannot_be_carved_is_refused_and_changes_nothing() {
    let mut session = child();
    let before = session.log.len();

    // A parent's prompt without its grant.
    sent(&mut session, 7, None);

    // A parent that may not start this profile.
    let mut stranger = lead();
    stranger.layers[0].agents.clear();
    sent(&mut session, 8, Some(stranger));

    let refused = |effect: &&Effect| matches!(effect, Effect::Refused(error) if error.name() == "NotStartable");
    assert_eq!(session.effects.iter().filter(refused).count(), 2);
    assert_eq!(session.log.len(), before);
    assert!(session.machine.state().queue().is_empty());
}

#[test]
fn the_decision_names_the_sessions_own_layer_and_rule() {
    // A `dev` whose own rules allow, deny and ask by turns, and a lead whose
    // rules say the opposite of every one of them.
    let own = layer(json!({
        "profile": "dev",
        "policy": {
            "shell": {"git .*": "allow", "git push.*": "deny", "make.*": "ask"},
            "agent": "allow",
        },
        "servers": {"jira": ["*"]},
        "mounts": ["ROOT"],
        "agents": ["dev"],
    }));
    let mut session = Session::new(Config {
        grant: Grant::root(Tree::default(), own),
        ..config(json!({}))
    });
    sent(&mut session, 7, Some(lead()));
    reply(
        &mut session,
        vec![
            ("status", "shell", json!({"command": "git status"})),
            ("push", "shell", json!({"command": "git push"})),
            ("make", "shell", json!({"command": "make"})),
        ],
    );

    // The record names the session's own layer, and its own rule.
    let status = policy(&session, "status").unwrap();
    assert_eq!(
        (status.layer, status.rule, status.decision),
        (0, Some(1), Some(Action::Allow))
    );
    assert_eq!(
        status.why.as_deref(),
        Some("shell rule 1 \"git .*\": allow")
    );
    let job = session.effects.iter().find_map(|effect| match effect {
        Effect::Run(job) => Some(job),
        _ => None,
    });
    assert_eq!(
        job.unwrap().grant.layers.len(),
        2,
        "a target gets the grant"
    );
    session.ran("status", lh_core::conversation::Status::Exited);

    // The lead allows a push; the child's own layer denies it, and stands.
    let push = policy(&session, "push").unwrap();
    assert_eq!((push.layer, push.rule), (0, Some(2)));
    assert_eq!(push.decision, Some(Action::Deny));
    assert_eq!(
        push.why.as_deref(),
        Some("shell rule 2 \"git push.*\": deny")
    );
    assert_eq!(result(&session, "push").reason, Some(Skip::Denied));

    // The lead's deny of a push and ask of a `make` are its own: the
    // child's own rule asks, and somebody can answer.
    assert!(policy(&session, "make").is_none(), "not decided yet");
    let asked = session.effects.iter().any(|effect| {
        matches!(effect, Effect::Live(lh_session::machine::Live::Asked { call, why, .. })
            if call == "make" && why == "shell rule 3 \"make.*\": ask")
    });
    assert!(asked);

    // The written layer is one of the grant in force, or the log is refused.
    let mut log = session.log.clone();
    let mut state = State::replay(&log).unwrap();
    let mut forged = push.clone();
    forged.tool_call_id = "make".into();
    forged.layer = 2;
    assert!(state.apply(&Record::Policy(forged)).is_err());

    log.push(Record::Grant(Box::new(Grant {
        tree: Tree::default(),
        layers: Vec::new(),
    })));
    assert!(State::replay(&log).is_err());
}

#[test]
fn a_legacy_log_whose_policy_names_a_parent_layer_still_folds() {
    // A log written before the layers above stopped voting may name one of
    // them. Under a 2-layer grant that layer is of the grant, so it folds.
    let mut session = Session::new(Config {
        grant: Grant::root(Tree::default(), dev()),
        ..config(json!({}))
    });
    sent(&mut session, 7, Some(lead()));
    reply(
        &mut session,
        vec![("status", "shell", json!({"command": "git status"}))],
    );

    let mut log = session.log.clone();
    let decided = log
        .iter_mut()
        .find_map(|record| match record {
            Record::Policy(policy) if policy.tool_call_id == "status" => Some(policy),
            _ => None,
        })
        .expect("the call was decided");
    decided.layer = 1;

    assert!(State::replay(&log).is_ok());
}

#[test]
fn only_the_own_layers_program_is_asked() {
    let own = layer(json!({
        "profile": "dev",
        "policy": {"shell": ["/bin/own"]},
    }));
    let mut parent = lead();
    parent.layers[0].policy = serde_json::from_value(json!({"shell": ["/bin/lead"]})).unwrap();

    let consulted = |session: &Session| -> Vec<String> {
        let program = |effect: &Effect| match effect {
            Effect::Consult { program, .. } => Some(program.words()[0].clone()),
            _ => None,
        };
        session.effects.iter().filter_map(program).collect()
    };
    let rule = |session: &mut Session, call: &str, action| {
        session.feed(Input::Ruled {
            call: call.into(),
            ruling: Ok(Ruling { action, why: None }),
        });
    };

    let mut session = Session::new(Config {
        grant: Grant::root(Tree::default(), own),
        ..config(json!({}))
    });
    sent(&mut session, 7, Some(parent));
    reply(
        &mut session,
        vec![
            ("a", "shell", json!({"command": "one"})),
            ("b", "shell", json!({"command": "two"})),
        ],
    );

    // The session's own program is asked, and only it.
    assert_eq!(consulted(&session), ["/bin/own"]);
    rule(&mut session, "a", Action::Allow);
    assert!(
        !consulted(&session)
            .iter()
            .any(|program| program == "/bin/lead"),
        "no program of the lead's is asked"
    );

    let a = policy(&session, "a").unwrap();
    assert_eq!((a.layer, a.decision), (0, Some(Action::Allow)));
    assert!(session.runs("a"));
    session.ran("a", lh_core::conversation::Status::Exited);

    // Its deny decides the next call, and no other program is asked.
    session.effects.clear();
    rule(&mut session, "b", Action::Deny);
    assert!(consulted(&session).is_empty());
    assert_eq!(policy(&session, "b").unwrap().decision, Some(Action::Deny));
}

#[test]
fn what_the_own_layer_offers_is_there_and_what_it_lacks_is_not() {
    // A `dev` whose own layer keeps `private` and `slack` and names `ops`,
    // none of which the lead has, and lacks `notes` and `jira`, which it has.
    let own = layer(json!({
        "profile": "dev",
        "policy": {"shell": "allow", "mcp": "allow", "agent": "allow"},
        "servers": {"slack": ["*"]},
        "mounts": ["ROOT", "private"],
        "agents": ["dev", "ops"],
    }));
    let mut session = Session::new(Config {
        grant: Grant::root(Tree::default(), own),
        ..config(json!({}))
    });
    sent(&mut session, 7, Some(lead()));
    reply(
        &mut session,
        vec![
            (
                "notes",
                "shell",
                json!({"command": "wc", "load": "notes/lead"}),
            ),
            ("jira", "mcp", json!({"server": "jira"})),
            ("slack", "mcp", json!({"server": "slack"})),
            (
                "ops",
                "agent",
                json!({"action": "send", "name": "helper", "profile": "ops", "prompt": "go"}),
            ),
            (
                "mount",
                "shell",
                json!({"command": "wc", "load": "private/notes"}),
            ),
        ],
    );

    let said = |id: &str| result(&session, id).error.clone().unwrap_or_default();

    // `notes` and `jira` are the lead's, and stay there.
    assert_eq!(
        said("notes"),
        "nothing is mounted as \"notes\" here; the mounts are ROOT, private"
    );
    assert_eq!(
        said("jira"),
        "unknown server \"jira\"; the servers are slack"
    );

    for id in ["notes", "jira"] {
        assert_eq!(result(&session, id).reason, Some(Skip::Invalid));
        assert!(policy(&session, id).is_none(), "{id} met no rule");
    }

    // `slack` is the child's own server, so discovery runs directly.
    assert!(session.runs("slack"));
    session.effects.clear();
    session.ran("slack", lh_core::conversation::Status::Exited);

    // `ops` is the child's own name, so the send is made.
    assert!(session.runs("ops"), "the lead has no say in a profile");
    session.effects.clear();
    session.ran("ops", lh_core::conversation::Status::Exited);

    // `private` is the child's own mount, so its files are read: a call the
    // lead could not make is frozen for its target here.
    assert!(
        session.has(|effect| matches!(effect, Effect::Freeze { call, .. } if call == "mount")),
        "the lead has no say in a mount"
    );
}

#[test]
fn what_a_child_offers_reaches_no_further_than_its_own_layer() {
    // The child's own layer asks about every call; the lead allows every
    // command. The lead's layers decide nothing of the child's calls.
    let own = layer(json!({"profile": "dev", "agents": ["dev"]}));
    let mut session = Session::new(Config {
        grant: Grant::root(Tree::default(), own),
        ..config(json!({}))
    });
    sent(&mut session, 7, Some(lead()));
    reply(
        &mut session,
        vec![("ls", "shell", json!({"command": "ls"}))],
    );

    assert!(policy(&session, "ls").is_none(), "not decided yet");
    let asked = session.effects.iter().any(|effect| {
        matches!(effect, Effect::Live(lh_session::machine::Live::Asked { call, why, .. })
            if call == "ls" && why == "no shell rule matches: ask")
    });
    assert!(asked, "the lead's allow is not the child's");
}

#[test]
fn a_humans_prompt_promotes_before_input_and_a_stale_parent_cannot_demote() {
    let mut initial = config(json!({}));
    initial.grant.tree.attended = false;
    let mut session = Session::new(initial);
    let mut stale = lead();
    stale.tree.attended = false;
    session.feed(Input::Prompt {
        own: None,
        attended: true,
        client: CLIENT.into(),
        key: 1,
        text: "help".into(),
        files: Vec::new(),
        origin: InputOrigin::View,
        grant: None,
    });
    assert_eq!(session.kinds()[..2], ["grant", "input"]);
    session.reply(calls(&[("ask", "make")]));
    assert!(session.machine.asked().is_some());
    session.feed(Input::Stop);
    sent(&mut session, 2, Some(stale));
    assert!(session.machine.state().grant().unwrap().tree.attended);
}
