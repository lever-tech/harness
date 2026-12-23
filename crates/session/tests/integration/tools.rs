//! All tools share durable policy, ordered execution and cancellation.
use super::common::*;
use lh_client::record::{Outcome, Record};
use lh_core::tool::Timeout;
use lh_core::{
    argv::{Argv, InputMode, Shell},
    conversation::{AgentAction, Assistant, Call, End, Message, Skip, Status, ToolMessage},
    policy::{Action, Approval},
    status::Phase,
};
use lh_session::{
    fold::State,
    machine::{Config, Effect, Input, Ruling, ShellLimits, ToolRequest},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};

/// The shared driver's policy defaults, with the server and the profiles
/// these tests name in the grant.
fn offered(policy: Value) -> Config {
    let mut config = config(policy);
    let own = &mut config.grant.own;

    own.servers.insert("server".into(), vec!["*".into()]);
    for profile in ["coder", "other"] {
        own.agents.insert(profile.into());
    }
    config
}

/// The same under `--auto`.
fn unasked(mut config: Config) -> Config {
    config.grant.tree.auto = true;
    config
}

/// Makes a provider call without bypassing the core argument parser.
fn call(id: &str, tool: &str, arguments: Value) -> Call {
    let mut call = Call::shell(id.into(), arguments.to_string());
    call.function.name = tool.into();

    call
}

/// Returns one assistant batch to the current request.
fn batch(session: &mut Session, calls: Vec<Call>) {
    session.reply(said(Assistant {
        tool_calls: calls,
        ..Assistant::text(String::new())
    }));
}

/// Begins with a known child but no worker activity to infer from it.
fn parent(config: Config) -> Session {
    let mut log = opening();
    log.push(Record::Child {
        name: "worker".into(),
        profile: "coder".into(),
        dispatch: None,
    });

    Session::resumed(config, log)
}

/// Gives a stored input to a session without asking a target to invent one.
fn stored(config: Config, name: &str) -> Session {
    let mut session = parent(unasked(config.clone()));
    session.prompt("prepare input");
    batch(
        &mut session,
        vec![call(
            "seed",
            "shell",
            json!({"command": "seed", "store": name}),
        )],
    );
    let value = serde_json::from_value(json!({"id": "ab".repeat(32), "kind": "bytes", "bytes": 1}))
        .unwrap();
    let message = ToolMessage::new(
        "seed".into(),
        lh_core::conversation::ToolResult {
            value: Some(value),
            ..lh_core::conversation::ToolResult::exited(0)
        },
        "stored".into(),
    );
    session.feed(Input::Ran {
        call: "seed".into(),
        ran: Ok(Box::new(message)),
    });
    session.reply(answer("ready"));

    let mut resumed = Session::resumed(config, session.log);
    resumed.keys = session.keys;

    resumed
}

/// Finds the worker request that was emitted for this call.
fn running<'a>(session: &'a Session, id: &str) -> &'a ToolRequest {
    session
        .effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Run(request) if request.request.call() == id => Some(&request.request),
            _ => None,
        })
        .expect("a worker was asked to run this call")
}

/// Reads an invalid or skipped result, not an assistant's description of it.
fn result<'a>(session: &'a Session, id: &str) -> &'a Message {
    session
        .log
        .iter()
        .find_map(|record| match record {
            Record::Message { message, .. } if message.tool_call_id() == Some(id) => {
                Some(message.as_ref())
            }
            _ => None,
        })
        .expect("the call has a result")
}

#[test]
fn an_allowed_mcp_call_runs_and_its_result_goes_back() {
    let mut session = Session::new(offered(json!({"mcp": {"server lookup": "allow"}})));
    session.prompt("look up");
    batch(
        &mut session,
        vec![call(
            "m1",
            "mcp",
            json!({
                "server": "server", "tool": "lookup", "arguments": {"query": "hello"},
                "timeout": 17, "store": "found"
            }),
        )],
    );

    let ToolRequest::Mcp(request) = running(&session, "m1") else {
        panic!("MCP request")
    };
    assert_eq!(request.arguments.server, "server");
    assert_eq!(request.arguments.timeout, Some(17));
    assert_eq!(request.arguments.store.as_deref(), Some("found"));
    assert_eq!(request.arguments.given().unwrap()["query"], "hello");
    let status = session.machine.status(session.now().at).unwrap();
    assert_eq!(status.phase, Phase::Tool);
    assert_eq!(status.call.as_deref(), Some("server lookup"));

    let policy = session.machine.state().decision("m1").unwrap();
    assert_eq!(policy.decision, Some(Action::Allow));
    assert_eq!(policy.rule, Some(1));
    assert_eq!(
        policy.mcp.as_ref().unwrap().arguments.as_ref().unwrap()["query"],
        "hello"
    );

    session.ran("m1", End::exited(0));
    let (_, request) = session.request_body();
    assert_eq!(request.messages.last().unwrap().tool_call_id(), Some("m1"));
    assert!(State::replay(&session.log).is_ok());
}

/// The record says what was decided on, and no two things a call can ask
/// read the same in it: a list names no tool, a describe a tool and nothing
/// it is given, and a call what it gives the tool, `{}` for nothing.
#[test]
fn what_an_mcp_call_asks_is_what_its_record_says() {
    let recorded = |arguments: Value| {
        let mut session = Session::new(offered(json!({"mcp": {"server.*": "allow"}})));
        session.prompt("ask");
        batch(&mut session, vec![call("m1", "mcp", arguments)]);

        let policy = session.machine.state().decision("m1").unwrap();
        serde_json::to_value(policy.mcp.as_ref().unwrap()).unwrap()
    };

    assert_eq!(
        recorded(json!({"server": "server"})),
        json!({"server": "server"})
    );
    assert_eq!(
        recorded(json!({"server": "server", "tool": "lookup", "schema": true})),
        json!({"server": "server", "tool": "lookup"})
    );
    for nothing in [
        json!({"server": "server", "tool": "lookup"}),
        json!({"server": "server", "tool": "lookup", "arguments": {}}),
    ] {
        assert_eq!(
            recorded(nothing),
            json!({"server": "server", "tool": "lookup", "arguments": {}})
        );
    }
    assert_eq!(
        recorded(json!({"server": "server", "tool": "lookup", "arguments": {"q": 1}})),
        json!({"server": "server", "tool": "lookup", "arguments": {"q": 1}})
    );
}

#[test]
fn a_denied_mcp_call_never_runs() {
    let mut session = Session::new(offered(json!({"mcp": {"server .*": "deny"}})));
    session.prompt("look up");
    batch(
        &mut session,
        vec![call(
            "m1",
            "mcp",
            json!({
                "server": "server", "tool": "lookup", "arguments": {}
            }),
        )],
    );

    assert!(!session.runs("m1"));
    assert_eq!(
        result(&session, "m1").result().unwrap().end.skip(),
        Some(Skip::Denied)
    );
}

#[test]
fn mcp_discovery_is_allowed_without_a_match_but_obeys_explicit_rules() {
    for arguments in [
        json!({"server": "server"}),
        json!({"server": "server", "tool": "lookup", "schema": true}),
    ] {
        let mut session = Session::new(offered(json!({})));
        session.prompt("discover");
        batch(&mut session, vec![call("m1", "mcp", arguments.clone())]);
        assert!(session.runs("m1"));
        assert!(
            session
                .machine
                .state()
                .decision("m1")
                .unwrap()
                .rule
                .is_none()
        );

        let mut denied = Session::new(offered(json!({"mcp": {".*": "deny"}})));
        denied.prompt("discover");
        batch(&mut denied, vec![call("m1", "mcp", arguments)]);
        assert!(!denied.runs("m1"));
    }
}

#[test]
fn unavailable_and_malformed_tools_get_invalid_results() {
    // A tool is one the frame offers, whatever the grant holds.
    let mut lone = opening();
    let Record::Frame(frame) = &mut lone[1] else {
        panic!("the frame comes second");
    };
    frame.tools.truncate(1);

    for (tool, args) in [
        (
            "mcp",
            json!({"server": "server", "tool": "t", "arguments": {}}),
        ),
        (
            "agent",
            json!({"action": "send", "name": "new", "profile": "coder", "prompt": "go"}),
        ),
        ("bash", json!({"command": "true"})),
    ] {
        let mut session = Session::resumed(offered(json!({})), lone.clone());
        session.prompt("go");
        batch(&mut session, vec![call("bad", tool, args)]);
        assert!(!session.runs("bad"));

        let said = result(&session, "bad");
        assert_eq!(said.result().unwrap().end.skip(), Some(Skip::Invalid));
        assert_eq!(
            said.content().unwrap(),
            format!("not run: unknown tool {tool:?}; the only tool is shell")
        );
    }

    for (config, tool, args) in [
        (auto(), "mcp", json!({"server": "server"})),
        (
            auto(),
            "agent",
            json!({"action": "send", "name": "new", "profile": "coder", "prompt": "go"}),
        ),
        (
            offered(json!({})),
            "mcp",
            json!({"server": "server", "arguments": {}}),
        ),
        (offered(json!({})), "agent", json!({"action": "wait"})),
        (
            offered(json!({})),
            "shell",
            json!({"command": "true", "view": true}),
        ),
    ] {
        let mut session = Session::new(config);
        session.prompt("go");
        batch(&mut session, vec![call("bad", tool, args)]);
        assert!(!session.runs("bad"));
        assert_eq!(
            result(&session, "bad").result().unwrap().end.skip(),
            Some(Skip::Invalid)
        );
        assert!(session.machine.state().decision("bad").is_none());
    }
}

#[test]
fn a_send_records_its_child_and_dispatch_before_running() {
    let mut session = stored(offered(json!({"agent": {"coder": "allow"}})), "notes");
    session.prompt("delegate");
    batch(
        &mut session,
        vec![call(
            "a1",
            "agent",
            json!({
                "action": "send", "name": "worker", "profile": "coder", "prompt": "implement", "attach": "notes"
            }),
        )],
    );

    let (seq, dispatch) = session
        .log
        .iter()
        .enumerate()
        .find_map(|(seq, record)| match record {
            Record::Child {
                name,
                profile,
                dispatch,
            } if dispatch.is_some() => {
                assert_eq!(name, "worker");
                assert_eq!(profile, "coder");
                dispatch.as_ref().map(|dispatch| (seq, dispatch))
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(dispatch.turn, 2);
    assert_eq!(dispatch.tool_call_id, "a1");
    assert_eq!(dispatch.parent_bytes, seq as u64);

    let ToolRequest::Agent(request) = running(&session, "a1") else {
        panic!("agent request")
    };
    assert_eq!(request.dispatch.as_ref(), Some(dispatch));
    assert!(matches!(&request.arguments.action,
        AgentAction::Send { profile: Some(profile), attach: Some(load), .. }
            if profile == "coder" && load == "notes"
    ));
    let policy = session.machine.state().decision("a1").unwrap();
    assert_eq!(policy.agent.as_deref(), Some("coder"));
    assert_eq!(
        serde_json::to_value(&policy.loads).unwrap(),
        json!([{
            "slot": "prompt", "name": "notes",
            "value": {"id": "ab".repeat(32), "kind": "bytes", "bytes": 1}
        }])
    );
    let job = session
        .effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Run(job) => Some(job),
            _ => None,
        })
        .unwrap();
    assert_eq!(job.loads, policy.loads);
    assert_eq!(session.phase(), Some(Phase::Agents));
    let status = session.machine.status(session.now().at).unwrap();
    assert_eq!(status.call.as_deref(), Some("worker (coder): implement"));

    let child = session
        .effects
        .iter()
        .position(|effect| {
            matches!(effect,
                Effect::Append(record) if matches!(record.as_ref(), Record::Child { .. })
            )
        })
        .unwrap();
    let run = session
        .effects
        .iter()
        .position(|effect| matches!(effect, Effect::Run(_)))
        .unwrap();
    let policy = session
        .effects
        .iter()
        .position(|effect| {
            matches!(effect,
                Effect::Append(record) if matches!(record.as_ref(), Record::Policy(_))
            )
        })
        .unwrap();
    let sync = session
        .effects
        .iter()
        .position(|effect| matches!(effect, Effect::Sync))
        .unwrap();
    assert!(policy < child && child < sync && sync < run);
}

#[test]
fn known_names_keep_their_profile_and_new_names_require_one() {
    let cfg = unasked(offered(json!({})));
    let mut session = parent(cfg);
    session.prompt("delegate");
    batch(
        &mut session,
        vec![
            call(
                "wrong",
                "agent",
                json!({"action": "send", "name": "worker", "profile": "other", "prompt": "go"}),
            ),
            call(
                "missing",
                "agent",
                json!({"action": "send", "name": "new", "prompt": "go"}),
            ),
            call(
                "right",
                "agent",
                json!({"action": "send", "name": "worker", "prompt": "go"}),
            ),
        ],
    );

    assert!(!session.runs("wrong"));
    assert!(!session.runs("missing"));
    assert!(
        result(&session, "wrong")
            .content()
            .unwrap()
            .contains("runs profile")
    );
    assert!(
        result(&session, "missing")
            .content()
            .unwrap()
            .contains("give its profile")
    );
    let ToolRequest::Agent(request) = running(&session, "right") else {
        panic!("agent request")
    };
    assert!(
        matches!(&request.arguments.action, AgentAction::Send { profile: Some(profile), .. } if profile == "coder")
    );
    assert!(request.dispatch.is_some());
}

#[test]
fn a_new_child_takes_the_one_allowed_profile_when_none_is_given() {
    let mut cfg = unasked(offered(json!({})));
    cfg.grant.own.agents.remove("other");
    let mut session = parent(cfg);
    session.prompt("delegate");
    batch(
        &mut session,
        vec![call(
            "new",
            "agent",
            json!({"action": "send", "name": "new", "prompt": "go"}),
        )],
    );

    let ToolRequest::Agent(request) = running(&session, "new") else {
        panic!("agent request")
    };
    assert!(
        matches!(&request.arguments.action, AgentAction::Send { profile: Some(profile), .. } if profile == "coder")
    );
}

#[test]
fn later_sends_resolve_profiles_only_after_the_earlier_send_returns() {
    let mut session = Session::new(offered(json!({"agent": {"coder": "allow"}})));
    session.prompt("delegate twice");
    batch(
        &mut session,
        vec![
            call(
                "first",
                "agent",
                json!({"action": "send", "name": "worker", "profile": "coder", "prompt": "one"}),
            ),
            call(
                "second",
                "agent",
                json!({"action": "send", "name": "worker", "prompt": "two"}),
            ),
        ],
    );
    assert!(session.machine.state().decision("second").is_none());
    assert!(!session.runs("second"));

    session.ran("first", End::exited(0));
    assert!(session.runs("second"));
    assert_eq!(
        session
            .machine
            .state()
            .decision("second")
            .unwrap()
            .agent
            .as_deref(),
        Some("coder")
    );
    let children = session
        .log
        .iter()
        .filter(|record| matches!(record, Record::Child { .. }))
        .count();
    assert_eq!(children, 2);
    let ToolRequest::Agent(request) = running(&session, "second") else {
        panic!("agent request")
    };
    assert!(request.dispatch.as_ref().unwrap().parent_bytes > 0);
}

#[test]
fn stops_bypass_rules_and_stopping_a_stop_only_kills_the_stop() {
    let mut session = parent(offered(json!({"agent": {".*": "deny"}})));
    session.prompt("stop");
    batch(
        &mut session,
        vec![call(
            "stop",
            "agent",
            json!({"action": "stop", "name": "worker"}),
        )],
    );
    assert_eq!(session.phase(), Some(Phase::Agents));
    let ToolRequest::Agent(request) = running(&session, "stop") else {
        panic!("agent request")
    };
    assert!(request.dispatch.is_none());
    assert!(matches!(&request.arguments.action, AgentAction::Stop { name } if name == "worker"));
    assert!(
        session
            .machine
            .state()
            .decision("stop")
            .unwrap()
            .rule
            .is_none()
    );

    session.feed(Input::Stop);
    assert!(session.has(|effect| matches!(effect, Effect::Kill { call } if call == "stop")));
    assert_eq!(session.phase(), Some(Phase::Stopping));
    assert_eq!(
        session
            .effects
            .iter()
            .filter(|effect| matches!(effect, Effect::Run(_)))
            .count(),
        1
    );
    session.ran("stop", End::Cancelled { exit: None });
    assert_eq!(outcome(&session), Outcome::Cancelled);
}

#[test]
fn mixed_batches_stay_in_tool_until_the_last_non_agent_result() {
    for agent_first in [false, true] {
        let mut session = parent(unasked(offered(json!({}))));
        session.prompt("work and stop");
        let shell = call("shell", "shell", json!({"command": "true"}));
        let stop = call("stop", "agent", json!({"action": "stop", "name": "worker"}));
        let calls = if agent_first {
            vec![stop, shell]
        } else {
            vec![shell, stop]
        };
        batch(&mut session, calls);
        assert_eq!(session.phase(), Some(Phase::Tool));

        if agent_first {
            session.ran("stop", End::exited(0));
            assert_eq!(session.phase(), Some(Phase::Tool));
        } else {
            session.ran("shell", End::exited(0));
            assert_eq!(session.phase(), Some(Phase::Agents));
        }
    }
}

#[test]
fn all_tool_kinds_recover_a_cut_log_to_sendable_context() {
    let mut session = Session::new(unasked(offered(json!({}))));
    session.prompt("delegate");
    batch(
        &mut session,
        vec![
            call(
                "send",
                "agent",
                json!({"action": "send", "name": "worker", "profile": "coder", "prompt": "go"}),
            ),
            call(
                "mcp",
                "mcp",
                json!({"server": "server", "tool": "lookup", "arguments": {}}),
            ),
            call("shell", "shell", json!({"command": "true"})),
        ],
    );
    assert!(matches!(session.log.last(), Some(Record::Child { .. })));
    let mut recovered = Session::resumed(offered(json!({})), session.log);
    let effects = recovered.machine.recover(recovered.now());
    recovered.take(effects);

    assert_eq!(
        result(&recovered, "send").result().unwrap().end.status(),
        Status::Interrupted
    );
    for id in ["mcp", "shell"] {
        assert_eq!(
            result(&recovered, id).result().unwrap().end.skip(),
            Some(Skip::NotRun)
        );
    }
    assert_eq!(outcome(&recovered), Outcome::Failed);
    assert!(State::replay(&recovered.log).is_ok());
    // The note, the prompt, the reply, its three results and the prompt.
    recovered.prompt("continue");
    assert_eq!(recovered.request_body().1.messages.len(), 7);
}

#[test]
fn mcp_and_agent_share_approval_program_and_stop_paths() {
    for (tool, arguments) in [
        (
            "mcp",
            json!({"server": "server", "tool": "lookup", "arguments": {}}),
        ),
        (
            "agent",
            json!({"action": "send", "name": "worker", "profile": "coder", "prompt": "go"}),
        ),
    ] {
        let mut session = Session::new(offered(json!({})));
        session.prompt("ask");
        batch(&mut session, vec![call("one", tool, arguments.clone())]);
        assert_eq!(session.phase(), Some(Phase::Approval));
        session.feed(Input::Answer {
            call: "one".into(),
            approval: Approval::AllowOnce,
            note: None,
        });
        assert!(session.runs("one"));
        session.feed(Input::Stop);
        assert!(session.has(|effect| matches!(effect, Effect::Kill { call } if call == "one")));
        session.ran("one", End::Cancelled { exit: None });
        assert_eq!(outcome(&session), Outcome::Cancelled);

        let mut awaiting = Session::new(offered(json!({})));
        awaiting.prompt("ask then stop");
        batch(&mut awaiting, vec![call("one", tool, arguments.clone())]);
        awaiting.feed(Input::Stop);
        assert_eq!(outcome(&awaiting), Outcome::Cancelled);
        assert!(!awaiting.runs("one"));

        let mut cfg = offered(json!({}));
        cfg.grant.tree.attended = false;
        let mut unattended = Session::new(cfg);
        unattended.prompt("ask");
        batch(&mut unattended, vec![call("one", tool, arguments.clone())]);
        assert_eq!(outcome(&unattended), Outcome::ApprovalRequired);
        assert!(!unattended.runs("one"));
        assert!(unattended.machine.state().child("worker").is_none());

        let mut rules = json!({});
        rules[tool] = json!(["judge"]);
        let mut consulted = Session::new(offered(rules));
        consulted.prompt("consult");
        batch(&mut consulted, vec![call("one", tool, arguments)]);
        assert!(consulted.has(|effect| matches!(effect, Effect::Consult { .. })));
        consulted.feed(Input::Stop);
        consulted.feed(Input::Ruled {
            call: "one".into(),
            ruling: Ok(Ruling {
                action: Action::Allow,
                why: None,
            }),
        });
        assert!(!consulted.runs("one"));
        assert_eq!(outcome(&consulted), Outcome::Cancelled);
    }
}

#[test]
fn policy_program_inputs_keep_mcp_loads_and_child_profiles() {
    for (tool, arguments, text, extra) in [
        (
            "mcp",
            json!({"server": "server", "tool": "lookup", "from": "args"}),
            "server lookup < \"args\"",
            json!({"loads": [{"slot": "arguments", "name": "args", "value": {"id": "ab".repeat(32), "kind": "bytes", "bytes": 1}}]}),
        ),
        (
            "mcp",
            json!({"server": "server", "tool": "lookup", "arguments": {"query": "hello"}}),
            "server lookup",
            json!({"arguments": {"query": "hello"}}),
        ),
        (
            "agent",
            json!({"action": "send", "name": "worker", "prompt": "go"}),
            "coder",
            json!({"name": "worker", "prompt": "go"}),
        ),
    ] {
        let mut rules = json!({});
        rules[tool] = json!(["judge"]);
        let mut session = stored(offered(rules), "args");
        session.prompt("consult");
        batch(&mut session, vec![call("one", tool, arguments)]);
        let input = session
            .effects
            .iter()
            .find_map(|effect| match effect {
                Effect::Consult { input, .. } => Some(input),
                _ => None,
            })
            .unwrap();
        assert_eq!(input["tool"], tool);
        assert_eq!(input["text"], text);
        assert_eq!(input["profile"], "default");
        for (key, value) in extra.as_object().unwrap() {
            assert_eq!(&input[key], value);
        }
        session.feed(Input::Ruled {
            call: "one".into(),
            ruling: Ok(Ruling {
                action: Action::Deny,
                why: Some("not here".into()),
            }),
        });
        assert_eq!(
            why(result(&session, "one").result().unwrap()),
            Some("not here")
        );
        assert!(!session.runs("one"));
    }
}

#[test]
fn each_shell_is_a_tool_of_its_name_with_its_own_launcher_and_rules() {
    // Two shells: `shell` through `sh -c`, `db` through `psql -c`.
    let mut log = opening();
    let db = json!({"name": "db", "launcher": ["psql", "-c"]});
    let tool = json!({"name": "db", "description": "Run a query.",
                      "parameters": {"properties": {}}});

    let Record::Session(header) = &mut log[0] else {
        panic!("the session comes first");
    };
    header.shells.push(serde_json::from_value(db).unwrap());

    let Record::Frame(frame) = &mut log[1] else {
        panic!("the frame comes second");
    };
    frame.tools.insert(1, tool);

    let rules = json!({"db": ["judge"], "shell": {"ls": "allow"}});
    let mut session = Session::resumed(config(rules), log);

    // The conversation says what each one's commands run through, in the
    // order the frame offers them; no description does.
    session.prompt("go");
    let (id, request) = session.request_body();
    assert_eq!(request.frame.tools[1]["description"], "Run a query.");
    assert_eq!(
        request.messages[0].content(),
        Some(
            "[`shell`: commands run as the last argument of `sh -c`]\n\
             [`db`: commands run as the last argument of `psql -c`]\n\
             [`mcp` servers: none]\n\
             [`agent` profiles: none]"
        )
    );

    let mut message = Assistant::text(String::new());
    message.tool_calls = vec![
        call("query", "db", json!({"command": "select 1"})),
        call("list", "shell", json!({"command": "ls"})),
        call("drop", "db", json!({"command": "ls"})),
    ];
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(said(message)),
    });

    // A rule is of the tool the call names, and a program reads what the
    // command runs through.
    let consulted = |session: &Session, id: &str| {
        let input = session.effects.iter().find_map(|effect| match effect {
            Effect::Consult { call, input, .. } if call == id => Some(input.clone()),
            _ => None,
        });

        input.expect("a program is asked about this call")
    };
    let allow = |session: &mut Session, id: &str| {
        session.feed(Input::Ruled {
            call: id.into(),
            ruling: Ok(Ruling {
                action: Action::Allow,
                why: None,
            }),
        });
    };
    let through = |session: &Session, id: &str| {
        let ToolRequest::Shell(call) = running(session, id) else {
            panic!("a command runs");
        };

        (call.name.clone(), call.shell.words().join(" "))
    };

    let input = consulted(&session, "query");
    assert_eq!(input["tool"], "db");
    assert_eq!(input["text"], "select 1");
    assert_eq!(input["launcher"], json!(["psql", "-c"]));
    assert!(input.get("shell").is_none());

    allow(&mut session, "query");
    assert_eq!(through(&session, "query"), ("db".into(), "psql -c".into()));
    session.ran("query", End::exited(0));

    // `ls` is allowed of `shell` alone.
    assert_eq!(through(&session, "list"), ("shell".into(), "sh -c".into()));
    session.ran("list", End::exited(0));
    assert_eq!(consulted(&session, "drop")["text"], "ls");
}

/// A shell named `name`, running through `words`, with `cwd`, `input` and
/// `env` as its record says.
fn shell(name: &str, words: &[&str], cwd: Option<&str>, input: InputMode) -> Shell {
    let argv = (words.iter())
        .map(|word| (*word).to_owned())
        .collect::<Vec<_>>();

    Shell {
        name: name.into(),
        launcher: Argv::try_from(argv).unwrap(),
        cwd: cwd.map(Into::into),
        input,
        env: BTreeMap::new(),
    }
}

/// A session of two shells besides the one every profile begins with: `db`
/// runs `psql -c` in `/srv/db` with a variable of its own, and `raw` reads
/// its commands on its stdin. The profile says of each how long a call may
/// take and how much of its output the model reads.
fn two_shells(config: Config) -> Session {
    let mut db = shell("db", &["psql", "-c"], Some("/srv/db"), InputMode::Arg);
    db.env.insert("PGDATABASE".into(), "srv".into());
    let raw = shell("raw", &["/bin/sh"], None, InputMode::Stdin);

    let mut log = opening();
    let Record::Session(header) = &mut log[0] else {
        panic!("the session comes first");
    };
    header.shells.push(db);
    header.shells.push(raw);

    let Record::Frame(frame) = &mut log[1] else {
        panic!("the frame comes second");
    };
    for name in ["db", "raw"] {
        let tool = json!({"name": name, "parameters": {"properties": {}}});
        frame.tools.push(tool);
    }

    let config = Config {
        shells: vec![
            ShellLimits {
                name: "shell".into(),
                timeout: 60.into(),
                max_timeout: lh_core::conversation::TIMEOUT_LIMIT.into(),
                output_bytes: 32768,
                moves: false,
            },
            ShellLimits {
                name: "db".into(),
                timeout: 7.into(),
                max_timeout: lh_core::conversation::TIMEOUT_LIMIT.into(),
                output_bytes: 4096,
                moves: false,
            },
            ShellLimits {
                name: "raw".into(),
                timeout: 30.into(),
                max_timeout: lh_core::conversation::TIMEOUT_LIMIT.into(),
                output_bytes: 1024,
                moves: false,
            },
        ],
        ..config
    };

    Session::resumed(config, log)
}

#[test]
fn a_call_asks_for_no_more_time_than_its_shell_allows() {
    let asked = |most: Timeout, timeout: u32| {
        let mut config = auto();
        config.shells = vec![ShellLimits {
            max_timeout: most,
            ..limits("shell", 5, 1024)
        }];
        let mut session = Session::new(config);
        let arguments = json!({"command": "ls", "timeout": timeout});

        session.prompt("go");
        batch(&mut session, vec![call("go", "shell", arguments)]);
        session
    };
    let planned = |session: &Session| match running(session, "go") {
        ToolRequest::Shell(planned) => planned.timeout,
        _ => panic!("a command runs"),
    };
    let refused = |session: &Session| {
        assert!(!session.runs("go"));

        result(session, "go")
            .content()
            .unwrap_or_default()
            .to_owned()
    };

    // The most its shell allows is a time a call may ask for, and no more
    // is, nor is no limit.
    assert_eq!(planned(&asked(10.into(), 10)), 10.into());
    assert_eq!(
        refused(&asked(10.into(), 11)),
        "not run: timeout must be a whole number from 1 to 10, not 11"
    );
    assert_eq!(
        refused(&asked(10.into(), 0)),
        "not run: timeout must be a whole number from 1 to 10, not 0"
    );

    // A shell that allows any time allows none too.
    assert_eq!(planned(&asked(Timeout::Unlimited, 0)), Timeout::Unlimited);
    assert_eq!(planned(&asked(Timeout::Unlimited, 100_000)), 100_000.into());
}

#[test]
fn a_shell_call_says_where_and_how_it_runs_and_what_its_shell_allows() {
    let mut session = two_shells(auto());
    session.prompt("query");
    batch(
        &mut session,
        vec![call("query", "db", json!({"command": "select 1"}))],
    );

    // Where the command runs, where it goes, and what it finds there.
    let ToolRequest::Shell(planned) = running(&session, "query") else {
        panic!("a command runs");
    };
    assert_eq!(planned.shell.words(), ["psql", "-c"]);
    assert_eq!(planned.cwd.as_deref(), Some(Path::new("/srv/db")));
    assert_eq!(planned.input, InputMode::Arg);
    assert_eq!(planned.env["PGDATABASE"], "srv");
    // The deadline and the output of a call that names neither.
    assert_eq!(planned.timeout, 7.into());
    assert_eq!(planned.output_bytes, 4096);

    // A call that names a deadline keeps it, and the output is the shell's.
    let mut named = two_shells(auto());
    named.prompt("again");
    batch(
        &mut named,
        vec![call(
            "again",
            "db",
            json!({"command": "select 2", "timeout": 5}),
        )],
    );
    let ToolRequest::Shell(planned) = running(&named, "again") else {
        panic!("a command runs");
    };
    assert_eq!(planned.timeout, 5.into());
    assert_eq!(planned.output_bytes, 4096);

    // A shell the profile no longer names has the deadline and the output
    // of one that names neither.
    let mut dropped = auto();
    dropped.shells = Vec::new();
    let mut plain = Session::new(dropped);
    plain.prompt("go");
    batch(
        &mut plain,
        vec![call("go", "shell", json!({"command": "ls"}))],
    );
    let ToolRequest::Shell(planned) = running(&plain, "go") else {
        panic!("a command runs");
    };
    assert_eq!(planned.timeout, 60.into());
    assert_eq!(planned.output_bytes, 32768);
    assert_eq!(planned.cwd, None);
    assert!(planned.env.is_empty());
}

#[test]
fn a_policy_program_reads_where_a_shells_commands_run() {
    let asked = |session: &Session, id: &str| {
        let found = session.effects.iter().find_map(|effect| match effect {
            Effect::Consult { call, input, .. } if call == id => Some(input.clone()),
            _ => None,
        });

        found.expect("a program is asked about this call")
    };

    let mut session = two_shells(offered(json!({"db": ["judge"]})));
    session.prompt("consult");
    batch(
        &mut session,
        vec![call("query", "db", json!({"command": "select 1"}))],
    );

    // A program reads what the command runs through, and where: what it
    // read before is still there, so a rule of `launcher` still stands.
    let input = asked(&session, "query");
    assert_eq!(input["tool"], "db");
    assert_eq!(input["launcher"], json!(["psql", "-c"]));
    assert_eq!(input["cwd"], json!("/srv/db"));

    // A shell that says no directory has none to say.
    let mut plain = Session::new(offered(json!({"shell": ["judge"]})));
    plain.prompt("consult");
    batch(
        &mut plain,
        vec![call("list", "shell", json!({"command": "ls"}))],
    );
    let input = asked(&plain, "list");
    assert_eq!(input["launcher"], json!(["sh", "-c"]));
    assert!(input.get("cwd").is_none(), "{input}");
}

#[test]
fn a_stdin_shell_allows_bare_load_and_refuses_load_with_command() {
    let mut session = two_shells(auto());
    session.prompt("feed");
    batch(
        &mut session,
        vec![call(
            "feed",
            "raw",
            json!({"command": "echo hi", "read": "notes"}),
        )],
    );

    // Its stdin is the command itself, so nothing else can be put there.
    assert!(!session.runs("feed"));
    let said = result(&session, "feed");
    assert_eq!(said.result().unwrap().end.skip(), Some(Skip::Invalid));
    assert_eq!(
        said.content().unwrap_or_default(),
        "not run: the tool \"raw\" reads its command on its stdin: \
         give the command as it is, without `read`"
    );

    // The command alone runs, on the stdin of the shell, with what its
    // shell and the profile say of it.
    let mut session = two_shells(auto());
    session.prompt("feed");
    batch(
        &mut session,
        vec![call("feed", "raw", json!({"command": "echo hi"}))],
    );
    let ToolRequest::Shell(planned) = running(&session, "feed") else {
        panic!("a command runs");
    };
    assert_eq!(planned.command.as_deref(), Some("echo hi"));
    assert_eq!(planned.input, InputMode::Stdin);
    assert_eq!(planned.cwd, None);
    assert_eq!(planned.timeout, 30.into());
    assert_eq!(planned.output_bytes, 1024);

    // Bare `load` without a command never spawns the shell, so it is allowed
    // on a stdin shell too.
    let mut session = two_shells(auto());
    session.prompt("read");
    batch(
        &mut session,
        vec![call("read", "raw", json!({"read": "/"}))],
    );
    assert!(session.has(|effect| matches!(effect, Effect::Freeze { call, .. } if call == "read")));
}

#[test]
fn invalid_sends_and_unknown_child_actions_never_schedule_a_worker() {
    for args in [
        json!({"action": "send", "name": "worker", "profile": "other", "prompt": "go"}),
        json!({"action": "send", "name": "new", "prompt": "go"}),
        // A send has no value to keep, and wait/status are no longer actions.
        json!({"action": "send", "name": "worker", "profile": "coder", "prompt": "go", "store": "answer"}),
        json!({"action": "send", "name": "WORKER", "profile": "coder", "prompt": "go"}),
        json!({"action": "wait", "names": ["worker"]}),
        json!({"action": "status"}),
        json!({"action": "stop", "name": "missing"}),
    ] {
        let mut session = parent(unasked(offered(json!({}))));
        let children = session
            .log
            .iter()
            .filter(|record| matches!(record, Record::Child { .. }))
            .count();
        session.prompt("go");
        batch(&mut session, vec![call("bad", "agent", args)]);
        assert!(!session.has(|effect| matches!(effect, Effect::Run(_))));
        assert_eq!(
            result(&session, "bad").result().unwrap().end.skip(),
            Some(Skip::Invalid)
        );
        assert_eq!(
            session
                .log
                .iter()
                .filter(|record| matches!(record, Record::Child { .. }))
                .count(),
            children
        );
    }
}

#[test]
fn auto_keeps_denies_and_promotes_asks_for_all_tools_with_view_offered() {
    for (tool, args) in [
        (
            "mcp",
            json!({"server": "server", "tool": "lookup", "arguments": {}}),
        ),
        (
            "agent",
            json!({"action": "send", "name": "worker", "profile": "coder", "prompt": "go"}),
        ),
        ("shell", json!({"command": "true", "view": true})),
    ] {
        // Explicit deny rules stay denied even under `--auto`.
        let denied = Config {
            view: true,
            ..unasked(offered(
                json!({"mcp": {".*": "deny"}, "agent": {".*": "deny"}, "shell": {".*": "deny"}}),
            ))
        };
        let mut session = Session::new(denied);
        session.prompt("go");
        batch(&mut session, vec![call("one", tool, args.clone())]);
        assert!(!session.runs("one"));
        let policy = session
            .log
            .iter()
            .find_map(|record| match record {
                Record::Policy(policy) if policy.tool_call_id == "one" => Some(policy),
                _ => None,
            })
            .expect("policy record for denied call");
        assert_eq!(policy.decision, Some(Action::Deny));
        assert_eq!(policy.rule, Some(1));

        // Explicit ask rules are promoted to allow under `--auto`.
        let asked = Config {
            view: true,
            ..unasked(offered(
                json!({"mcp": {".*": "ask"}, "agent": {".*": "ask"}, "shell": {".*": "ask"}}),
            ))
        };
        let mut session = Session::new(asked);
        session.prompt("go");
        batch(&mut session, vec![call("one", tool, args)]);
        assert!(session.runs("one"));
        let policy = session.machine.state().decision("one").unwrap();
        assert_eq!(policy.decision, Some(Action::Allow));
        assert_eq!(policy.rule, Some(1));
        assert!(
            policy
                .why
                .as_deref()
                .is_some_and(|why| why.contains("allowed by --auto"))
        );
    }
}

#[test]
fn a_stop_in_the_same_batch_sees_the_child_created_by_its_send() {
    let mut session = Session::new(unasked(offered(json!({}))));
    session.prompt("delegate then stop");
    batch(
        &mut session,
        vec![
            call(
                "send",
                "agent",
                json!({"action": "send", "name": "worker", "profile": "coder", "prompt": "go"}),
            ),
            call("stop", "agent", json!({"action": "stop", "name": "worker"})),
        ],
    );
    assert!(!session.runs("stop"));
    session.ran("send", End::exited(0));
    let ToolRequest::Agent(request) = running(&session, "stop") else {
        panic!("agent stop")
    };
    assert!(matches!(&request.arguments.action, AgentAction::Stop { name } if name == "worker"));
}
