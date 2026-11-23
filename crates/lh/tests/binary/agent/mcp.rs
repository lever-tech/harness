/// The fake MCP server, when a test runs this binary as one.
#[test]
fn mcp_server() {
    lh_testkit::mcp_server();
}
fn tool_call(index: usize, id: &str, tool: &str, arguments: Value) -> Value {
    let arguments = arguments.to_string();
    json!({"index":index,"id":id,"type":"function","function":{"name":tool,"arguments":arguments}})
}
fn declared(captured: &lh_testkit::Captured) -> Vec<String> {
    let body = body(captured);
    let tools = body["tools"].as_array().unwrap().iter();
    let name = |tool: &Value| tool.get("function").unwrap_or(tool)["name"].to_string();
    tools
        .map(|tool| name(tool).trim_matches('"').to_owned())
        .collect()
}
fn items(captured: &lh_testkit::Captured) -> Vec<Value> {
    let body = body(captured);
    let items = body["messages"].as_array().or(body["input"].as_array());
    let mut flat = Vec::new();
    for item in items.unwrap() {
        match (&body["system"], item["content"].as_array()) {
            (Value::Array(_), Some(blocks)) => flat.extend(blocks.iter().cloned()),
            _ => flat.push(item.clone()),
        }
    }
    flat
}
fn tool_result(captured: &lh_testkit::Captured, id: &str) -> String {
    let items = items(captured);
    let found = items.iter().find(|item| {
        item["tool_call_id"] == id
            || (item["type"] == "function_call_output" && item["call_id"] == id)
            || (item["type"] == "tool_result" && item["tool_use_id"] == id)
    });
    let found = found.unwrap_or_else(|| panic!("no result for {id}"));
    let text = found.get("content").or(found.get("output")).unwrap();
    text.as_str().unwrap().to_owned()
}
fn fake_mcp(dir: &Path) -> (PathBuf, Vec<String>) {
    let log = dir.join("mcp.log");
    let clock = lh_testkit::clock(dir);
    let command = lh_testkit::mcp_command("agent::mcp_server", &log, &clock, "2025-06-18");
    (log, command)
}
fn mcp(index: usize, id: &str, arguments: Value) -> Value {
    tool_call(index, id, "mcp", arguments)
}

#[test]
fn mcp_tools_says_what_each_profile_does_with_each_tool() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let (_, fake) = fake_mcp(dir);
    // The server notes its environment as it starts.
    let seen = dir.join("server-env");
    let note = format!("env > '{}'; exec \"$@\"", seen.display());
    let shell = ["/bin/sh", "-c", &note, "sh"].map(String::from);
    let command = [shell.to_vec(), fake].concat();
    let make_profile = |mcp: Value| {
        let mut p = lh_testkit::profile("fixture", "http://127.0.0.1:9");
        p["model"]["provider"]["allow_http"] = json!(true);
        p["model"]["provider"]["api_key_command"] = json!("printf synthetic-held");
        p["mcp"] = mcp;
        p
    };
    let mut a = make_profile(json!([{"server": "servers/fake", "tools": ["e*", "structured"]}]));
    a["policy"] = json!({"mcp": {"fake echo": "allow", "fake s.*": ["./judge"]}});
    // `a` shows only some tools; `b` exposes all tools under its own policy.
    let mut b = make_profile(json!(["servers/fake"]));
    b["policy"] = json!({"mcp": {"fake (echo|env)": "allow", "fake fail": "deny"}});
    // No profile offers `idle`, so it never starts: it would fail.
    let servers = json!({"fake": {"command": command}, "idle": {"command": ["/nonexistent/idle"]}});
    let config = json!({"default": "a", "servers": servers, "profiles": {"a": a, "b": b}});
    write(&dir.join("config"), config);
    let tools = |args: &[&str]| {
        let mut command = lh(dir);
        command.env("LH_TEST_KEPT", "kept");
        crate::command::output(
            command
                .args(["mcp", "tools", "--config", "config"])
                .args(args),
        )
    };
    let output = tools(&[]);
    lh_testkit::succeeded(&output);
    assert_eq!(
        stdout(&output),
        "fake echo · a allow, b allow\n\
        fake fail · a hidden, b deny\n\
        fake structured · a program, b ask\n\
        fake parts · a hidden, b ask\n\
        fake crash · a hidden, b ask\n\
        fake slow · a hidden, b ask\n\
        fake ping · a hidden, b ask\n\
        fake env · a ask, b allow\n"
    );
    // As in a turn, the server gets lh's variables whole; listing fetches
    // no key.
    let env = fs::read_to_string(&seen).unwrap();
    assert!(
        env.contains("LH_TEST_KEPT=kept") && !env.contains("synthetic-held"),
        "{env}"
    );

    assert_eq!(tools(&["fake"]).stdout, output.stdout);
    for name in ["nope", "idle"] {
        let output = tools(&[name]);
        assert_eq!(output.status.code(), Some(1));
        let stderr = stderr(&output);
        let names = stderr.contains("UnknownServer") && stderr.contains("servers: fake\n");
        assert!(names, "{stderr}");
    }
}

#[test]
fn checking_an_mcp_tool_takes_from_the_calls_time_limit() {
    let echo = json!({"server":"fake","tool":"echo","arguments":{},"timeout":30});
    let replies = vec![
        response(&chat(Some(json!([mcp(0, "echo", echo)])))),
        finished(),
    ];
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let (log, command) = fake_mcp(dir);
    let peer = Peer::start(replies);
    let server = json!({"command":command});
    let mut profile = lh_testkit::profile("fixture", &peer.url);
    profile["model"]["provider"]["allow_http"] = json!(true);
    profile["mcp"] = json!(["servers/fake"]);
    profile["policy"] = json!({"mcp": {"fake echo": "allow"}});
    configure_servers(dir, profile, json!({"fake": server}));
    // Listing, to check the tool, takes 40 of the call's 30 seconds: 20
    // for each of its two pages.
    let mut command = turned(dir, "go");
    command.env("LH_TEST_MCP_LIST_MS", "20000");
    lh_testkit::succeeded(&crate::command::output(&mut command));
    let result = tool_result(&peer.finish()[1], "echo");
    // The limit passes while the list is read, so the call has no time left
    // and never goes out.
    assert!(result.starts_with("timed out"), "{result}");
    // So the call never went out.
    let seen = fs::read_to_string(&log).unwrap();
    assert!(seen.contains(r#""method":"tools/list""#), "{seen}");
    assert!(!seen.contains(r#""method":"tools/call""#), "{seen}");
}

#[test]
fn a_call_runs_when_the_server_cannot_list_and_a_dead_server_says_why() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let (log, command) = fake_mcp(dir);
    let calls = json!([
        mcp(
            0,
            "echo",
            json!({"server":"fake","tool":"echo","arguments":{"text":"hi"}})
        ),
        mcp(
            1,
            "dead",
            json!({"server":"dead","tool":"echo","arguments":{}})
        ),
    ]);
    let peer = Peer::start(vec![response(&chat(Some(calls))), finished()]);
    let servers = json!({
        "fake": {"command":command},
        "dead": {"command":["/nonexistent/server"]},
    });
    let mut profile = lh_testkit::profile("fixture", &peer.url);
    profile["model"]["provider"]["allow_http"] = json!(true);
    profile["mcp"] = json!(["servers/fake", "servers/dead"]);
    profile["policy"] = json!({"mcp": "allow"});
    configure_servers(dir, profile, servers);
    let mut run = turned(dir, "go");
    run.env("LH_TEST_MCP_LIST_FAIL", "1");
    lh_testkit::succeeded(&crate::command::output(&mut run));
    let requests = peer.finish();
    // A failed listing is no evidence against the call: the server's own
    // answer is, and this one works.
    assert_eq!(
        tool_result(&requests[1], "echo"),
        "exit 0\n\n{\"text\":\"hi\"}"
    );
    let seen = fs::read_to_string(&log).unwrap();
    assert!(seen.contains(r#""method":"tools/list""#), "{seen}");
    assert!(seen.contains(r#""method":"tools/call""#), "{seen}");
    // A server that never starts fails the call with its own reason, not
    // with a listing error, and not by hanging.
    let dead = tool_result(&requests[1], "dead");
    assert!(
        dead.starts_with("the MCP server failed\nserver \"dead\": "),
        "{dead}"
    );
    assert!(dead.contains("/nonexistent/server did not start"), "{dead}");
}

#[test]
fn mcp_tools_says_when_a_servers_list_is_past_the_size_lh_keeps() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let (_, fake) = fake_mcp(dir);
    let mut profile = lh_testkit::profile("fixture", "http://127.0.0.1:9");
    profile["model"]["provider"]["allow_http"] = json!(true);
    profile["mcp"] = json!(["servers/fake"]);
    let server = json!({"command": fake});
    let config = json!({"default": "a", "servers": {"fake": server}, "profiles": {"a": profile}});
    write(&dir.join("config"), config);
    let mut command = lh(dir);
    // 1100 tools of 16 KiB are one line of 18 MB: past what lh reads.
    command.env("LH_TEST_MCP_LIST", "1,1100");
    command.env("LH_TEST_MCP_FAT", "1");
    let output = crate::command::output(command.args(["mcp", "tools", "--config", "config"]));
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let said = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        said.contains("its answer was past the size lh keeps"),
        "{said}"
    );
}

#[test]
fn mcp_tools_says_how_many_tools_it_left_out() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let (_, fake) = fake_mcp(dir);
    let mut profile = lh_testkit::profile("fixture", "http://127.0.0.1:9");
    profile["model"]["provider"]["allow_http"] = json!(true);
    profile["mcp"] = json!(["servers/fake"]);
    let server = json!({"command": fake});
    let config = json!({"default": "a", "servers": {"fake": server}, "profiles": {"a": profile}});
    write(&dir.join("config"), config);
    let mut command = lh(dir);
    // 600 tools of 16 KiB are one line of 9.4 MiB, which lh reads, and
    // twice the catalog it keeps.
    command.env("LH_TEST_MCP_LIST", "1,600");
    command.env("LH_TEST_MCP_FAT", "1");
    let output = crate::command::output(command.args(["mcp", "tools", "--config", "config"]));
    lh_testkit::succeeded(&output);
    let said = stdout(&output);
    let listed = (said.lines())
        .filter(|line| line.starts_with("fake t0_"))
        .count();
    assert!(listed > 0 && listed < 600, "{listed}: {said}");
    // The header says how many it left out, and it is the whole line.
    let left = format!("fake · {} more tools were too large to keep", 600 - listed);
    assert_eq!(said.lines().next(), Some(left.as_str()), "{said}");
    assert_eq!(said.lines().count(), listed + 1, "{said}");
}

#[test]
fn mcp_tools_lists_for_the_servers_own_timeout() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let (_, fake) = fake_mcp(dir);
    let mut profile = lh_testkit::profile("fixture", "http://127.0.0.1:9");
    profile["model"]["provider"]["allow_http"] = json!(true);
    profile["mcp"] = json!(["servers/fake"]);
    let server = json!({"command": fake, "timeout_s": 1});
    let config = json!({"default": "a", "servers": {"fake": server}, "profiles": {"a": profile}});
    write(&dir.join("config"), config);
    let mut command = lh(dir);
    // Listing moves the clock 5 s, past the server's own 1 s deadline.
    command.env("LH_TEST_MCP_LIST_MS", "5000");
    let output = crate::command::output(command.args(["mcp", "tools", "--config", "config"]));
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let said = format!("{}{}", stdout(&output), stderr(&output));
    assert!(said.contains("no list within 1s"), "{said}");
}

#[test]
fn a_tool_the_catalog_left_out_is_not_refused() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let (_, command) = fake_mcp(dir);
    let calls = json!([
        mcp(
            0,
            "deep",
            json!({"server":"fake","tool":"t0_599","arguments":{}})
        ),
        mcp(1, "nodesc", json!({"server":"fake","tool":"t0_599"})),
        mcp(2, "list", json!({"server":"fake"})),
    ]);
    let peer = Peer::start(vec![response(&chat(Some(calls))), finished()]);
    let server = json!({"command":command});

    let mut profile = lh_testkit::profile("fixture", &peer.url);
    profile["model"]["provider"]["allow_http"] = json!(true);
    profile["mcp"] = json!(["servers/fake"]);
    profile["policy"] = json!({"mcp": "allow"});
    configure_servers(dir, profile, json!({"fake": server}));
    let mut run = turned(dir, "go");
    // 600 tools of 16 KiB: the catalog keeps about 510, so `t0_599` is one
    // it left out, and the catalog is no evidence against calling it.
    run.env("LH_TEST_MCP_LIST", "1,600");
    run.env("LH_TEST_MCP_FAT", "1");
    lh_testkit::succeeded(&crate::command::output(&mut run));
    let requests = peer.finish();
    assert_eq!(tool_result(&requests[1], "deep"), "exit 0\n\nt0_599");
    // Nothing describes it, and the text says why instead of "no tool".
    let described = tool_result(&requests[1], "nodesc");
    assert!(described.contains("has no description here"), "{described}");
    assert!(
        described.contains("more tools than lh keeps"),
        "{described}"
    );
    // A list in a turn says how many tools it left out, too.
    let listed = tool_result(&requests[1], "list");
    let kept = (listed.lines())
        .filter(|line| line.starts_with("t0_"))
        .count();
    assert!(kept > 0 && kept < 600, "{kept}");
    let left = format!("… {} more tools were too large to keep", 600 - kept);
    assert!(listed.trim_end().ends_with(&left), "{listed}");
}

#[test]
fn mcp_tools_starts_stdio_in_the_configs_directory() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let setup = dir.join("setup");
    fs::create_dir(&setup).unwrap();
    let (_, fake) = fake_mcp(dir);
    let shell = ["/bin/sh", "-c", "pwd > server-dir; exec \"$@\"", "sh"].map(String::from);
    let command = [shell.to_vec(), fake].concat();
    let source = json!({
        "servers": {"fake": {"command": command}},
        "profiles": {"a": {
            "model": {"id": "fixture", "provider": {"endpoint": "https://provider.invalid"}},
            "mcp": ["servers/fake"]
        }}
    });
    fs::write(setup.join("config.yaml"), source.to_string()).unwrap();
    let output = lh_testkit::output(
        lh_testkit::lh(env!("CARGO_BIN_EXE_lh"), dir)
            .args(["mcp", "tools", "--config", "setup/config.yaml"])
    );
    lh_testkit::succeeded(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("fake echo"));
    assert_eq!(
        fs::read_to_string(setup.join("server-dir")).unwrap().trim(),
        setup.canonicalize().unwrap().to_str().unwrap()
    );
    assert!(!dir.join("server-dir").exists());
}

#[test]
fn mcp_tools_supports_profile_including_hidden_and_json() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let (_, fake) = fake_mcp(dir);
    let make_profile = |mcp: Value| {
        let mut p = lh_testkit::profile("fixture", "http://127.0.0.1:9");
        p["model"]["provider"]["allow_http"] = json!(true);
        p["mcp"] = mcp;
        p
    };
    let mut secret = make_profile(json!([{"server": "servers/fake", "tools": ["echo", "fail"]}]));
    secret["hidden"] = json!(true);
    secret["policy"] = json!({"mcp": {"fake echo": "allow", "fake fail": "deny"}});
    let servers = json!({"fake": {"command": fake}});
    let config = json!({
        "default": "shown",
        "servers": servers,
        "profiles": {
            "shown": make_profile(json!([])),
            "secret": secret,
        },
    });
    write(&dir.join("config"), config);

    let mut cmd = lh(dir);
    let out = crate::command::output(cmd.args([
        "mcp",
        "tools",
        "--config",
        "config",
        "--profile",
        "secret",
        "--json",
    ]));
    lh_testkit::succeeded(&out);
    let lines: Vec<serde_json::Value> = stdout(&out)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let echo = lines.iter().find(|v| v["tool"] == "echo").unwrap();
    assert_eq!(echo, &json!({"server": "fake", "tool": "echo", "profiles": {"secret": "allow"}}));
    let fail = lines.iter().find(|v| v["tool"] == "fail").unwrap();
    assert_eq!(fail, &json!({"server": "fake", "tool": "fail", "profiles": {"secret": "deny"}}));
    let env = lines.iter().find(|v| v["tool"] == "env").unwrap();
    assert_eq!(env, &json!({"server": "fake", "tool": "env", "profiles": {"secret": "hidden"}}));
}
