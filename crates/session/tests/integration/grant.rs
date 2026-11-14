//! A session's authority: the grant in the log, carving on a parent's
//! prompt, and every layer's say in a decision. `docs/contract.md`, 9.
use super::common::*;
use lh_core::{
    conversation::{Call, Message, Role, Skip, ToolResult},
    grant::{Edge, Grant, Layer, Tree},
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
        "agents": {"dev": "carved"},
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
        "agents": {"dev": "carved", "ops": "carved"},
    }))
}

/// A `dev` session nobody has sent anything: its own layer alone.
fn child() -> Session {
    let config = Config {
        grant: Grant::root(Tree::default(), dev()),
        mcp: true,
        agents: true,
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

    // The lead was narrowed meanwhile: so is the child, from this prompt on.
    let mut narrowed = lead();
    narrowed.layers[0].servers.clear();
    sent(&mut session, 9, Some(narrowed));
    assert_eq!(grants(&session).len(), 3);
    assert!(!session.machine.state().grant().unwrap().shows("jira", None));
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

    let refused = |effect: &&Effect| matches!(effect, Effect::Refused { error, .. } if error.name() == "NotStartable");
    assert_eq!(session.effects.iter().filter(refused).count(), 2);
    assert_eq!(session.log.len(), before);
    assert!(session.machine.state().queue().is_empty());
}

#[test]
fn the_decision_names_the_layer_that_decided() {
    let mut session = child();
    sent(&mut session, 7, Some(lead()));
    reply(
        &mut session,
        vec![
            ("status", "shell", json!({"command": "git status"})),
            ("push", "shell", json!({"command": "git push"})),
            ("make", "shell", json!({"command": "make"})),
        ],
    );

    // Both layers allow: the record names the session's own rule.
    let status = policy(&session, "status").unwrap();
    assert_eq!((status.layer, status.decision), (0, Some(Action::Allow)));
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

    // The child's own profile allows every command; the lead's does not.
    let push = policy(&session, "push").unwrap();
    assert_eq!((push.layer, push.rule), (1, Some(2)));
    assert_eq!(push.decision, Some(Action::Deny));
    assert_eq!(
        push.why.as_deref(),
        Some("lead: shell rule 2 \"git push.*\": deny")
    );
    assert_eq!(result(&session, "push").reason, Some(Skip::Denied));

    // No rule of the lead matches `make`: it asks, and somebody can answer.
    assert!(policy(&session, "make").is_none(), "not decided yet");
    let asked = session.effects.iter().any(|effect| {
        matches!(effect, Effect::Live(lh_session::machine::Live::Asked { call, why, .. })
            if call == "make" && why == "lead: no shell rule matches: ask")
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
fn each_layers_program_is_asked_in_turn_until_one_denies() {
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

    // One program at a time: the lead's only once the session's own allowed.
    assert_eq!(consulted(&session), ["/bin/own"]);
    rule(&mut session, "a", Action::Allow);
    assert_eq!(consulted(&session), ["/bin/own", "/bin/lead"]);
    assert!(
        policy(&session, "a").is_none(),
        "no line before every layer said"
    );

    rule(&mut session, "a", Action::Allow);
    assert_eq!(policy(&session, "a").unwrap().layer, 0);
    assert!(session.runs("a"));
    session.ran("a", lh_core::conversation::Status::Exited);

    // The session's own program denies: the lead's is not asked about it.
    session.effects.clear();
    rule(&mut session, "b", Action::Deny);
    assert!(consulted(&session).is_empty());
    assert_eq!(policy(&session, "b").unwrap().decision, Some(Action::Deny));
}

#[test]
fn what_some_layer_does_not_offer_is_not_there() {
    let mut session = child();
    sent(&mut session, 7, Some(lead()));
    reply(
        &mut session,
        vec![
            ("slack", "mcp", json!({"server": "slack"})),
            (
                "write",
                "mcp",
                json!({"server": "jira", "tool": "delete_issue", "arguments": {}}),
            ),
            (
                "mount",
                "shell",
                json!({"command": "wc", "load": "private/notes"}),
            ),
            (
                "ops",
                "agent",
                json!({"name": "helper", "profile": "ops", "prompt": "go"}),
            ),
            (
                "read",
                "mcp",
                json!({"server": "jira", "tool": "get_issue", "arguments": {}}),
            ),
        ],
    );

    // Each is the child's own to ask for, and not the lead's to give.
    let said = |id: &str| result(&session, id).error.clone().unwrap_or_default();

    assert_eq!(
        said("slack"),
        "unknown server \"slack\"; the servers are jira"
    );
    assert!(said("write").starts_with("server \"jira\" has no tool \"delete_issue\""));
    assert_eq!(
        said("mount"),
        "nothing is mounted as \"private\" here; the mounts are ROOT"
    );
    assert_eq!(
        said("ops"),
        "profile \"ops\" cannot be started here; the profiles are dev"
    );

    for id in ["slack", "write", "mount", "ops"] {
        assert_eq!(result(&session, id).reason, Some(Skip::Invalid));
        assert!(policy(&session, id).is_none(), "{id} met no rule");
    }

    // What every layer shows goes on to the rules: the lead has none for it.
    assert!(policy(&session, "read").is_none());
    assert!(session.has(|effect| matches!(effect, Effect::Live(_))));
    assert!(!session.has(|effect| matches!(effect, Effect::Run(_))));
}

#[test]
fn a_wide_edge_leaves_the_child_its_own_authority_and_the_trees_values() {
    let mut parent = lead();
    parent.tree.auto = true;
    parent.layers[0].agents.insert("dev".into(), Edge::Wide);

    let mut session = child();
    sent(&mut session, 7, Some(parent));

    let held = session.machine.state().grant().unwrap();
    assert_eq!(held.layers.len(), 1);
    assert!(
        held.tree.auto,
        "what the person set at the root holds here too"
    );
    assert_eq!(held.tree.running, 4);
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
