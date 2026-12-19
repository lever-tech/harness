//! The old MCP contracts through addressed daemon effects and the real stdio leaf.
use super::common::now;
use lh_core::{
    argv::Argv,
    conversation::{Call, McpArguments, McpAsk, McpInput, Message, Status, Tool},
};
use lh_daemon::{
    actor::{Actor, Mail, Workers},
    open,
    workers::Host,
};
use lh_host::{
    clock::Clock,
    config::Config,
    executor::Variables,
    file::{self, Directory},
};
use lh_session::machine::{Input, Job, McpCall, ToolRequest};
use lh_testkit::{TempDir, mcp_command, profile, tempdir, write};
use serde_json::{Value, json};
use std::{
    fs,
    sync::{Arc, mpsc::Receiver},
};

/// A subprocess server, with the same scripted protocol cases as the host leaf's tests.
#[test]
fn server() {
    lh_testkit::mcp_server();
}

struct Fixture {
    actor: Actor<Host>,
    mailbox: Receiver<Mail>,
    root: TempDir,
    next: usize,
}

impl Fixture {
    /// Real configured workers, with optional wire faults and a shared or frozen injected clock.
    fn new(offered: Value, env: &[(&str, &str)], shared_clock: bool) -> Self {
        Self::configured(offered, env, shared_clock, &[], true)
    }

    fn with_media(offered: Value, env: &[(&str, &str)], media: &[&str], has_shell: bool) -> Self {
        Self::configured(offered, env, false, media, has_shell)
    }

    fn configured(
        offered: Value,
        env: &[(&str, &str)],
        shared_clock: bool,
        media: &[&str],
        has_shell: bool,
    ) -> Self {
        let root = tempdir();
        let path = root.path().join("config.json");
        let clock_path = root.path().join("clock");
        let command = mcp_command(
            "mcp::server",
            &root.path().join("received"),
            &clock_path,
            "2025-06-18",
        );
        let mut p = profile("m", "http://127.0.0.1:1");
        p["mcp"] = offered;
        if !media.is_empty() {
            p["model"]["media"] = json!(media);
        }
        if !has_shell {
            p["shells"] = json!([]);
        }
        write(
            &path,
            json!({
                "default": "fixture",
                "servers": {"fake": {"command": command}},
                "profiles": {"fixture": p},
            }),
        );
        let mut config = Config::load(&path, None, None).unwrap();
        let mut variables: Vec<_> = std::env::vars_os().collect();
        variables.extend(
            env.iter()
                .map(|(key, value)| ((*key).into(), (*value).into())),
        );
        config.variables = Arc::new(Variables::new(variables));
        let clock = Clock::test(shared_clock.then_some(clock_path));
        let (opening, machine) = open::configured(&config, super::common::here(), "root", &clock);
        let workers = Host::new(config, root.path(), &opening[0], clock);
        let dir = Directory::open(root.path()).unwrap();
        let (actor, mailbox) = Actor::create(&dir, &opening, machine, workers, now(0)).unwrap();
        Self {
            actor,
            mailbox,
            root,
            next: 0,
        }
    }

    /// Hands a frozen address directly to the worker: no log read or actor pumping is needed.
    fn start(&mut self, mut value: Value, load: Option<&str>) -> String {
        let number = self.next;
        self.next += 1;
        let id = format!("call-{number}");
        // Read as the model's own call is: what the worker is given is what
        // the session would give it.
        if value.get("server").is_none() {
            value["server"] = "fake".into();
        }
        let mut written = Call::shell(id.clone(), value.to_string());
        written.function.name = "mcp".into();
        let arguments = match written.tool(false) {
            Ok(Tool::Mcp(arguments)) => arguments,
            _ => panic!("not an mcp call: {value}"),
        };
        let load_name = arguments.from().map(str::to_owned);
        let call = Job {
            grant: self.actor.machine().state().grant().unwrap().clone(),
            request: ToolRequest::Mcp(McpCall {
                tool_call_id: id.clone(),
                arguments: Arc::new(arguments),
            }),
            ordinal: number,
            loads: load
                .map(|file| {
                    let objects = lh_host::objects::Objects::open(self.root.path()).unwrap();
                    let value = objects
                        .snapshot(
                            fs::File::open(self.root.path().join(file)).unwrap(),
                            lh_core::value::VALUE_LIMIT,
                            lh_core::value::Kind::Bytes,
                        )
                        .unwrap();
                    lh_core::value::Load {
                        slot: "arguments".into(),
                        name: load_name.clone().unwrap(),
                        value,
                    }
                })
                .into_iter()
                .collect(),
        };
        let back = self.actor.handle();
        self.actor.workers().run(call, back);
        id
    }

    /// One terminal answer, not a stream of second attempts.
    fn finish(&self, id: &str) -> std::result::Result<Box<Message>, String> {
        let Mail::Input(Input::Ran { call, ran }) =
            self.mailbox.recv_timeout(lh_testkit::HANG).unwrap()
        else {
            panic!("nonterminal MCP input");
        };
        assert_eq!(call, id);
        assert!(self.mailbox.try_recv().is_err());
        ran
    }

    /// Runs one effect to completion within the hang guard.
    fn run(&mut self, value: Value) -> Box<Message> {
        let id = self.start(value, None);
        self.finish(&id).unwrap()
    }

    /// Complete JSON-RPC lines the fake server actually received.
    fn received(&self) -> Vec<Value> {
        let path = self.root.path().join("received");
        if !path.exists() {
            return vec![];
        }
        let text = fs::read_to_string(path).unwrap();
        text.lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }
}

/// List/describe are shared catalogs; calls reuse the process and retain structured/error semantics.
#[test]
fn listing_description_calls_errors_and_process_reuse() {
    let mut fixture = Fixture::new(
        json!([{"server": "servers/fake", "tools": ["e*", "fail", "structured"]}]),
        &[],
        true,
    );
    let listed = fixture.run(json!({}));
    let text = listed.content.as_deref().unwrap();
    assert!(text.contains("echo: Gives its arguments back."));
    assert!(!text.contains("crash:"));
    let described = fixture.run(json!({"tool":"echo","schema":true}));
    assert!(described.content.as_deref().unwrap().contains("input:"));
    let echoed = fixture.run(json!({"tool":"echo","arguments":{"a":[1]}}));
    assert!(echoed.content.as_deref().unwrap().contains(r#"{"a":[1]}"#));
    let failed = fixture.run(json!({"tool":"fail","arguments":{}}));
    assert_eq!(failed.result.as_ref().unwrap().exit_code, Some(1));
    assert!(failed.content.as_deref().unwrap().contains("it failed"));
    let structured = fixture.run(json!({"tool":"structured","arguments":{}}));
    assert!(structured.content.as_deref().unwrap().contains("\"n\": 1"));
    assert_eq!(
        fixture
            .received()
            .iter()
            .filter(|value| value["method"] == "initialize")
            .count(),
        1
    );
}

/// What the model is told is what runs: a tool named is called, with nothing
/// where it gave no arguments, and described only where `schema` asks.
#[test]
fn a_tool_named_without_arguments_is_called_and_schema_describes_it() {
    let mut fixture = Fixture::new(json!(["servers/fake"]), &[], true);
    let calls = |fixture: &Fixture| {
        let received = fixture.received();
        let call = |value: &&Value| value["method"] == "tools/call";

        received.iter().filter(call).count()
    };

    let described = fixture.run(json!({"tool":"echo","schema":true}));
    assert!(described.content.as_deref().unwrap().contains("input:"));
    assert_eq!(calls(&fixture), 0);

    let called = fixture.run(json!({"tool":"echo"}));
    assert_eq!(calls(&fixture), 1, "{:?}", called.content);
    assert!(called.content.as_deref().unwrap().contains("{}"));

    let empty = fixture.run(json!({"tool":"echo","arguments":{}}));
    assert_eq!(calls(&fixture), 2, "{:?}", empty.content);
}

/// Configuration lookup and catalog existence are leaves; authority is checked by the machine.
#[test]
fn missing_servers_and_unknown_catalog_tools_are_clear_errors() {
    let mut fixture = Fixture::new(
        json!([{"server": "servers/fake", "tools": ["echo"]}]),
        &[],
        true,
    );
    let id = fixture.start(json!({"server":"other"}), None);
    assert!(
        fixture
            .finish(&id)
            .unwrap_err()
            .contains("unknown server \"other\"")
    );
    assert!(fixture.received().is_empty());
    let mut all = Fixture::new(json!(["servers/fake"]), &[], true);
    let message = all.run(json!({"tool":"absent","arguments":{}}));
    assert_eq!(
        message.result.as_ref().unwrap().error.as_deref(),
        Some("UnknownTool")
    );
    assert!(
        message
            .content
            .as_deref()
            .unwrap()
            .contains("not run: server \"fake\" has no tool \"absent\"")
    );
    assert!(
        !all.received()
            .iter()
            .any(|value| value["method"] == "tools/call")
    );
}

/// Loaded JSON is strict, store saves whole output, and long text uses the shell's truncation envelope.
#[test]
fn frozen_load_store_and_capture_limits() {
    let mut fixture = Fixture::new(json!(["servers/fake"]), &[], true);
    file::create_file(
        &fixture.root.path().join("tool-90.bin"),
        br#"{"loaded":[1]}"#,
    )
    .unwrap();
    let id = fixture.start(
        json!({"tool":"echo","from":"args","store":"saved"}),
        Some("tool-90.bin"),
    );
    let message = fixture.finish(&id).unwrap();
    assert!(
        message
            .content
            .as_deref()
            .unwrap()
            .contains("stored as \"saved\"")
    );
    assert_eq!(
        fs::read_to_string(
            lh_host::objects::Objects::open(fixture.root.path())
                .unwrap()
                .path(&message.result.as_ref().unwrap().value.as_ref().unwrap().id)
        )
        .unwrap(),
        r#"{"loaded":[1]}"#
    );
    file::create_file(&fixture.root.path().join("bad.bin"), br#"{"a":1,"a":2}"#).unwrap();
    let id = fixture.start(json!({"tool":"echo","from":"bad"}), Some("bad.bin"));
    assert!(
        fixture
            .finish(&id)
            .unwrap_err()
            .contains("must hold the arguments as one JSON object")
    );
    // Text past what the model reads is cut, and the whole stays stored.
    let long = "x".repeat(40_000);
    let message = fixture.run(json!({"tool":"echo","arguments":{"text":long}}));
    let content = message.content.as_deref().unwrap();
    assert!(
        content.contains("omitted; full output in \"2\""),
        "{content}"
    );
    assert!(content.len() < long.len(), "{}", content.len());
    assert!(
        fs::metadata(
            lh_host::objects::Objects::open(fixture.root.path())
                .unwrap()
                .path(&message.result.as_ref().unwrap().value.as_ref().unwrap().id)
        )
        .unwrap()
        .len()
            > 40_000
    );
}

/// A server's failure publishes the preserved stderr immediately, not eventually after the result.
#[test]
fn failing_server_keeps_stderr_before_ran() {
    let mut fixture = Fixture::new(json!(["servers/fake"]), &[], true);
    let message = fixture.run(json!({"tool":"crash","arguments":{}}));
    assert_eq!(
        message.result.as_ref().unwrap().error.as_deref(),
        Some("ServerFailed")
    );
    assert!(
        message
            .content
            .as_deref()
            .unwrap()
            .contains("its stderr is in mcp-fake.log")
    );
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("mcp-fake.log")).unwrap(),
        "crashing on purpose\n"
    );
}

/// Kill cancels the actual stdio request; the persistent server remains usable afterward.
#[test]
fn kill_cancels_mcp_and_the_server_can_answer_the_next_call() {
    let mut fixture = Fixture::new(json!(["servers/fake"]), &[], false);
    let id = fixture.start(json!({"tool":"slow","arguments":{}}), None);
    assert!(lh_testkit::until(|| fixture
        .received()
        .iter()
        .any(|value| value["method"] == "tools/call")));
    fixture.actor.workers().kill(&id);
    let message = fixture.finish(&id).unwrap();
    assert_eq!(message.result.as_ref().unwrap().status, Status::Cancelled);
    assert!(
        message
            .result
            .as_ref()
            .unwrap()
            .value
            .as_ref()
            .unwrap()
            .partial
    );
    let message = fixture.run(json!({"tool":"echo","arguments":{}}));
    assert_eq!(message.result.as_ref().unwrap().exit_code, Some(0));
    assert_eq!(
        fixture
            .received()
            .iter()
            .filter(|value| value["method"] == "initialize")
            .count(),
        1
    );
}

/// Provider-independent test time drives a real MCP timeout and forces the next call to restart it.
#[test]
fn mcp_timeout_stops_the_server_and_restarts_on_next_use() {
    let mut fixture = Fixture::new(json!(["servers/fake"]), &[], true);
    let message = fixture.run(json!({"tool":"slow","arguments":{},"timeout":1}));
    assert_eq!(message.result.as_ref().unwrap().status, Status::Timeout);
    assert!(
        message
            .result
            .as_ref()
            .unwrap()
            .value
            .as_ref()
            .unwrap()
            .partial
    );
    let message = fixture.run(json!({"tool":"echo","arguments":{}}));
    assert_eq!(message.result.as_ref().unwrap().exit_code, Some(0));
    assert_eq!(
        fixture
            .received()
            .iter()
            .filter(|value| value["method"] == "initialize")
            .count(),
        2
    );
}

/// A refused catalog is not evidence that a named tool is absent: the call is still sent once.
#[test]
fn catalog_failure_does_not_hide_a_valid_call() {
    let mut fixture = Fixture::new(
        json!(["servers/fake"]),
        &[("LH_TEST_MCP_LIST_FAIL", "1")],
        true,
    );
    let message = fixture.run(json!({"tool":"echo","arguments":{"a":1}}));
    assert_eq!(message.result.as_ref().unwrap().exit_code, Some(0));
    assert_eq!(
        fixture
            .received()
            .iter()
            .filter(|value| value["method"] == "tools/call")
            .count(),
        1
    );
}

/// A wire-size overflow preserves a bounded prefix without poisoning the shared process.
#[test]
fn oversized_answer_keeps_prefix_and_server() {
    let mut fixture = Fixture::new(
        json!(["servers/fake"]),
        &[("LH_TEST_MCP_OVERSIZED", "1")],
        true,
    );
    let message = fixture.run(json!({"tool":"huge","arguments":{}}));
    let result = message.result.as_ref().unwrap();
    assert_eq!(result.status, Status::Limit);
    assert!(result.value.as_ref().unwrap().partial);
    assert_eq!(result.error.as_deref(), Some("OutputLimit"));
    assert!(
        message
            .content
            .as_deref()
            .unwrap()
            .contains("the server is still running")
    );
    assert_eq!(
        fs::metadata(
            lh_host::objects::Objects::open(fixture.root.path())
                .unwrap()
                .path(&result.value.as_ref().unwrap().id)
        )
        .unwrap()
        .len(),
        lh_core::conversation::OUTPUT_LIMIT as u64
    );
    let message = fixture.run(json!({"tool":"echo","arguments":{}}));
    assert_eq!(message.result.as_ref().unwrap().exit_code, Some(0));
    assert_eq!(
        fixture
            .received()
            .iter()
            .filter(|value| value["method"] == "initialize")
            .count(),
        1
    );
}

#[path = "mcp/values.rs"]
mod values;

/// A failing local stdio MCP server (e.g. exiting on startup or rejecting initialize)
/// must propagate immediately from `tools(false)` without re-spawning for `call_raw`.
#[test]
fn failing_stdio_server_is_not_spawned_twice_on_tool_call() {
    let root = tempdir();
    let counter = root.path().join("spawns");
    let script = root.path().join("fail-mcp.sh");
    fs::write(
        &script,
        format!("#!/bin/sh\necho x >> \"{}\"\nexit 1\n", counter.display()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    }

    let path = root.path().join("config.json");
    let mut p = profile("m", "http://127.0.0.1:1");
    p["mcp"] = json!(["servers/broken"]);
    write(
        &path,
        json!({
            "default": "fixture",
            "servers": {"broken": {"command": [script]}},
            "profiles": {"fixture": p},
        }),
    );

    let config = Config::load(&path, None, None).unwrap();
    let clock = Clock::test(None);
    let (opening, machine) = open::configured(&config, super::common::here(), "root", &clock);
    let workers = Host::new(config, root.path(), &opening[0], clock);
    let dir = Directory::open(root.path()).unwrap();
    let (mut actor, mailbox) = Actor::create(&dir, &opening, machine, workers, now(0)).unwrap();

    let call = Job {
        grant: actor.machine().state().grant().unwrap().clone(),
        request: ToolRequest::Mcp(McpCall {
            tool_call_id: "call-broken".into(),
            arguments: Arc::new(McpArguments {
                server: "broken".into(),
                ask: McpAsk::Call {
                    tool: "echo".into(),
                    arguments: McpInput::Given(serde_json::Map::new()),
                },
                store: None,
                timeout: None,
            }),
        }),
        ordinal: 0,
        loads: Vec::new(),
    };
    let back = actor.handle();
    actor.workers().run(call, back);

    let Mail::Input(Input::Ran { call, ran }) = mailbox.recv_timeout(lh_testkit::HANG).unwrap()
    else {
        panic!("expected terminal MCP input");
    };
    assert_eq!(call, "call-broken");
    let message = ran.unwrap();
    assert_eq!(
        message.result.as_ref().unwrap().error.as_deref(),
        Some("ServerFailed")
    );
    let spawns = fs::read_to_string(&counter).unwrap();
    assert_eq!(
        spawns.lines().count(),
        1,
        "failing stdio MCP server should only be spawned once, got: {spawns:?}"
    );
}

#[test]
fn stdio_server_rejecting_initialize_with_jsonrpc_error_is_not_spawned_twice() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir();
    let counter = root.path().join("init-err-spawns");
    let script = root.path().join("reject-init.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\necho x >> '{}'\nread -r line\nprintf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{{\"code\":-32603,\"message\":\"bad init\"}}}}'\n",
            counter.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    let path = root.path().join("config.json");
    let mut p = profile("m", "http://127.0.0.1:1");
    p["mcp"] = json!(["servers/broken"]);
    write(
        &path,
        json!({
            "default": "fixture",
            "servers": {"broken": {"command": [script]}},
            "profiles": {"fixture": p},
        }),
    );

    let config = Config::load(&path, None, None).unwrap();
    let clock = Clock::test(None);
    let (opening, machine) = open::configured(&config, super::common::here(), "root", &clock);
    let workers = Host::new(config, root.path(), &opening[0], clock);
    let dir = Directory::open(root.path()).unwrap();
    let (mut actor, mailbox) = Actor::create(&dir, &opening, machine, workers, now(0)).unwrap();

    let call = Job {
        grant: actor.machine().state().grant().unwrap().clone(),
        request: ToolRequest::Mcp(McpCall {
            tool_call_id: "call-init-err".into(),
            arguments: Arc::new(McpArguments {
                server: "broken".into(),
                ask: McpAsk::Call {
                    tool: "echo".into(),
                    arguments: McpInput::Given(serde_json::Map::new()),
                },
                store: None,
                timeout: None,
            }),
        }),
        ordinal: 0,
        loads: Vec::new(),
    };
    let back = actor.handle();
    actor.workers().run(call, back);

    let Mail::Input(Input::Ran { call, ran }) = mailbox.recv_timeout(lh_testkit::HANG).unwrap()
    else {
        panic!("expected terminal MCP input");
    };
    assert_eq!(call, "call-init-err");
    let message = ran.unwrap();
    assert_eq!(
        message.result.as_ref().unwrap().error.as_deref(),
        Some("ServerFailed")
    );
    let spawns = fs::read_to_string(&counter).unwrap();
    assert_eq!(
        spawns.lines().count(),
        1,
        "stdio server rejecting initialize should only be spawned once, got: {spawns:?}"
    );
}
