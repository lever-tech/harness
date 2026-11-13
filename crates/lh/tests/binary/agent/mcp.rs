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
fn no_tool(tool: &str) -> String {
    format!(r#"not run: server "fake" has no tool "{tool}"; list them with {{"server":"fake"}}"#)
}

#[test]
#[ignore = "gap: G09 MCP visibility, listing deadlines and partial-output limits differ"]
fn mcp_lists_and_describes_freely_and_every_call_asks() {
    for wire in WIRES {
        let tmp = lh_testkit::tempdir();
        let dir = tmp.path();
        let (log, command) = fake_mcp(dir);
        let first = json!([
            mcp(0, "list", json!({"server":"fake","store":"tools"})),
            tool_call(1, "read", "shell", json!({"command":"cat","load":"tools"})),
            mcp(2, "describe", json!({"server":"fake","tool":"echo"})),
            mcp(3, "server", json!({"server":"other"})),
            mcp(4, "tool", json!({"server":"fake","tool":"none"})),
        ]);
        let echo = json!({"server":"fake","tool":"echo","arguments":{"text":"hi"}});
        let second = json!([mcp(0, "call", echo)]);
        let gone = json!([mcp(0, "gone", json!({"server":"fake"}))]);
        let replies = [Some(first), None, Some(second), Some(gone), None, None];
        let peer = Peer::start(replies.map(|calls| response(&stream(wire, calls))).into());
        // Allowing every command allows no MCP call.
        let mut config = json!({"endpoint":peer.url,"model":"fixture","wire":wire,
            "allow_http":true,"policy":{"shell":"allow"},"mcp":["fake"],
            "mcp_servers":{"fake":{"command":command}}});
        configure(dir, config.clone());
        lh_testkit::succeeded(&run(dir, "first"));
        let output = run(dir, "second");
        assert_eq!(output.status.code(), Some(4), "{wire}: {}", stderr(&output));
        // The call was asked, not run.
        let logged = logged(dir);
        let asked = r#""reason":"approval_required""#;
        assert!(logged.contains(asked), "{wire}: {logged}");
        let call = r#""mcp":{"server":"fake","tool":"echo","arguments":{"text":"hi"}}"#;
        assert!(logged.contains(call), "{wire}: {logged}");
        let seen = fs::read_to_string(&log).unwrap();
        assert!(seen.contains(r#""method":"tools/list""#), "{wire}: {seen}");
        assert!(!seen.contains(r#""method":"tools/call""#), "{wire}: {seen}");
        assert!(
            crate::command::path(dir, "session/mcp-fake.log").exists(),
            "{wire}"
        );
        // Without servers, the tool stays declared for the session that
        // called it, and a call says none is available; a new session
        // lacks it.
        let fields = config.as_object_mut().unwrap();
        fields.remove("mcp");
        fields.remove("mcp_servers");
        configure(dir, config);
        lh_testkit::succeeded(&run(dir, "third"));
        lh_testkit::succeeded(&run_at(dir, "./other", "fourth", &[]));
        let requests = peer.finish();
        assert_eq!(requests.len(), 6, "{wire}");
        assert_eq!(declared(&requests[0]), ["shell", "mcp"], "{wire}");
        let listed = "echo: Gives its arguments back.\nfail: Fails.\nstructured\n\
            parts: Parts other than text.\ncrash: Exits.\nslow: Never answers.\nping: Asks lh.\nenv: Gives its environment.\n";
        let result = |id| tool_result(&requests[1], id);
        let list = result("list");
        assert!(
            list.starts_with("exit 0\nstored as \"tools\""),
            "{wire}: {list}"
        );
        assert_eq!(result("read"), format!("exit 0\n\n{listed}"), "{wire}");
        let describe = result("describe");
        assert!(
            describe.contains("Second line.\n\ninput: {"),
            "{wire}: {describe}"
        );
        let server = r#"not run: unknown server "other"; the servers are fake"#;
        assert_eq!(result("server"), server, "{wire}");
        assert!(
            result("tool").starts_with("permanent: UnknownTool"),
            "{wire}"
        );
        assert!(result("tool").contains(&no_tool("none")), "{wire}");
        // The tools are the session's frame until applied; the servers a
        // call reaches are the config's now.
        assert_eq!(
            body(&requests[3])["tools"],
            body(&requests[0])["tools"],
            "{wire}"
        );
        let gone = r#"not run: unknown server "fake"; none is available now"#;
        assert_eq!(tool_result(&requests[4], "gone"), gone, "{wire}");
        assert_eq!(declared(&requests[5]), ["shell"], "{wire}");
    }
}

#[test]
#[ignore = "gap: G09 MCP visibility, listing deadlines and partial-output limits differ"]
fn mcp_shows_only_the_profiles_tools_and_runs_what_the_server_allows() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let (log, command) = fake_mcp(dir);
    let call = |tool: &str| json!({"server":"fake","tool":tool,"arguments":{}});
    let first = json!([
        mcp(0, "list", json!({"server":"fake"})),
        mcp(1, "describe", json!({"server":"fake","tool":"ping"})),
        mcp(2, "hidden", call("crash")),
        mcp(3, "none", call("none")),
        mcp(4, "echo", call("echo")),
        mcp(5, "env", call("env")),
    ]);
    // A call that asks stops its whole batch: it comes in a reply of its own.
    let asks = json!([mcp(0, "fail", call("fail"))]);
    let second = json!([mcp(0, "again", call("fail"))]);
    let replies = [Some(first), Some(asks), Some(second), None];
    let peer = Peer::start(replies.map(|calls| response(&chat(calls))).into());
    // Shell rules never reach MCP: allowing every command allows no call.
    let server = json!({"command":command});
    let policy = json!({"shell":"allow","mcp":{"fake (echo|env)":"allow"}});
    let mut config = json!({"endpoint":peer.url,"model":"fixture",
        "allow_http":true,"policy":policy,"api_key_command":"printf turn-synthetic",
        "mcp":["fake e*","fake fail","fake structured"],"mcp_servers":{"fake":server}});
    configure(dir, config.clone());
    let run = |prompt: &str| {
        let mut command = turned(dir, prompt);
        command.env("OPENAI_API_KEY", "sk-synthetic");
        command.env("LINEAR_API_KEY", "lin-synthetic");
        command.env("KEY_HOLDER", "turn-synthetic");
        crate::command::output(&mut command)
    };
    let output = run("first");
    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
    // The allowed calls ran; the others asked, and the hidden one never
    // reached the server.
    let policies: Vec<_> = (of_type(&self::log(dir), "policy").into_iter())
        .map(|record| (record["tool_call_id"].clone(), record["decision"].clone()))
        .collect();
    let expected = [
        ("list", "allow"),
        ("echo", "allow"),
        ("env", "allow"),
        ("fail", "ask"),
    ];
    assert_eq!(
        policies,
        expected.map(|(id, decision)| (json!(id), json!(decision)))
    );
    let calls: Vec<_> = (records(&log).into_iter())
        .filter(|message| message["method"] == "tools/call")
        .map(|message| message["params"]["name"].clone())
        .collect();
    assert_eq!(calls, ["echo", "env"]);
    // The profile shows every tool now, and the policy allows them all.
    config["mcp"] = json!(["fake"]);
    config["policy"]["mcp"] = json!("allow");
    configure(dir, config);
    lh_testkit::succeeded(&run("second"));
    let requests = peer.finish();
    assert_eq!(requests.len(), 4);
    let result = |id| tool_result(&requests[1], id);
    let listed = "echo: Gives its arguments back.\nfail: Fails.\nstructured\n\
        env: Gives its environment.\n";
    assert!(result("list").ends_with(listed), "{}", result("list"));
    // A hidden tool reads as one that does not exist.
    assert_eq!(result("describe"), no_tool("ping"));
    assert_eq!(result("hidden"), no_tool("crash"));
    assert_eq!(result("none"), no_tool("none"));
    assert!(result("echo").starts_with("exit 0\n"), "{}", result("echo"));
    let fail = tool_result(&requests[2], "fail");
    assert!(fail.starts_with("not run"), "{fail}");
    // The server gets lh's environment whole: lh judges no value.
    let env = result("env");
    let vars: Value = serde_json::from_str(&env[env.find('{').unwrap()..]).unwrap();
    assert_eq!(vars["LINEAR_API_KEY"], "lin-synthetic", "{vars}");
    assert_eq!(vars["OPENAI_API_KEY"], "sk-synthetic", "{vars}");
    assert_eq!(vars["KEY_HOLDER"], "turn-synthetic", "{vars}");
    assert_eq!(vars["HOME"], dir.to_str().unwrap(), "{vars}");
    let again = tool_result(&requests[3], "again");
    assert!(again.starts_with("exit 1\n"), "{again}");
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
    let profile = |mcp| json!({"endpoint":"http://127.0.0.1:9","model":"fixture","mcp":mcp});
    // `b` replaces the file's policy whole; `a` shows only some tools.
    let mut b = profile(json!(["fake"]));
    b["policy"] = json!({"mcp": {"fake (echo|env)": "allow", "fake fail": "deny"}});
    // No profile offers `idle`, so it never starts: it would fail.
    let servers = json!({"fake":{"command":command},"idle":{"command":["/nonexistent/idle"]}});
    let config = json!({"default":"a","allow_http":true,"mcp_servers":servers,
        "api_key_command":"printf synthetic-held",
        "policy":{"mcp":{"fake echo":"allow","fake s.*":["./judge"]}},
        "profiles":{"a":profile(json!(["fake e*","fake structured"])),"b":b}});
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
#[ignore = "gap: G06 per-call policy dispatch differs from whole-batch-before-any-effect"]
fn policy_decides_the_whole_batch_before_any_effect() {
    // An `ask` no one can answer, after a call policy allows, stops the
    // batch before the allowed call runs. A denied MCP call never starts
    // its server, and neither does the unanswered one.
    for denied in [false, true] {
        let tmp = lh_testkit::tempdir();
        let dir = tmp.path();
        let (log, command) = fake_mcp(dir);
        let tool = if denied { "fail" } else { "echo" };
        let mcp = json!({"server":"fake","tool":tool,"arguments":{}});
        let calls = json!([call(0, "touch", "touch marker"), self::mcp(1, "mcp", mcp)]);
        let mut replies = vec![response(&chat(Some(calls)))];
        if denied {
            replies.push(finished());
        }
        let peer = Peer::start(replies);
        let policy = json!({"shell":{"touch marker":"allow"},"mcp":{"fake fail":"deny"}});
        configure(
            dir,
            json!({"endpoint":peer.url,"model":"fixture","allow_http":true,
                "mcp":["fake"],"mcp_servers":{"fake":{"command":command}},"policy":policy}),
        );
        let output = run(dir, "go");
        let code = if denied { 0 } else { 4 };
        assert_eq!(output.status.code(), Some(code), "denied {denied}");
        assert_eq!(dir.join("marker").exists(), denied);
        assert!(!log.exists(), "the server started");
        let requests = peer.finish();
        if denied {
            let result = tool_result(&requests[1], "mcp");
            assert!(result.contains("not run: denied by policy"), "{result}");
            assert!(result.contains("forbids this call"), "{result}");
        }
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
    configure(
        dir,
        json!({"endpoint":peer.url,"model":"fixture","allow_http":true,
            "mcp":["fake"],"mcp_servers":{"fake":server},"policy":{"mcp":{"fake echo":"allow"}}}),
    );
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
    configure(
        dir,
        json!({"endpoint":peer.url,"model":"fixture","allow_http":true,
            "mcp":["fake","dead"],"mcp_servers":servers,"policy":{"mcp":"allow"}}),
    );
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
    let profile = json!({"endpoint":"http://127.0.0.1:9","model":"fixture","mcp":["fake"]});
    let server = json!({"command":fake});
    let config = json!({"default":"a","allow_http":true,
        "mcp_servers":{"fake":server},"profiles":{"a":profile}});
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
#[ignore = "gap: G09 MCP tool description now reuses a cached catalog instead of fetching a second list"]
fn a_tool_the_server_stopped_naming_is_reported_as_gone() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let (_, command) = fake_mcp(dir);
    // Describing it is the first use: the list the call is checked against
    // still has `fail`, and the list it is described from does not.
    let calls = json!([mcp(0, "gone", json!({"server":"fake","tool":"fail"}))]);
    let peer = Peer::start(vec![response(&chat(Some(calls))), finished()]);
    let server = json!({"command":command});
    configure(
        dir,
        json!({"endpoint":peer.url,"model":"fixture","allow_http":true,
            "mcp":["fake"],"mcp_servers":{"fake":server},"policy":{"mcp":"allow"}}),
    );
    let mut run = turned(dir, "go");
    run.env("LH_TEST_MCP_LIST_CHANGED", "1");
    lh_testkit::succeeded(&crate::command::output(&mut run));
    let requests = peer.finish();
    assert_eq!(
        tool_result(&requests[1], "gone"),
        "exit 1\n\nserver \"fake\" no longer lists tool \"fail\"\n"
    );
}

#[test]
fn mcp_tools_says_how_many_tools_it_left_out() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let (_, fake) = fake_mcp(dir);
    let profile = json!({"endpoint":"http://127.0.0.1:9","model":"fixture","mcp":["fake"]});
    let server = json!({"command":fake});
    let config = json!({"default":"a","allow_http":true,
        "mcp_servers":{"fake":server},"profiles":{"a":profile}});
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
    let profile = json!({"endpoint":"http://127.0.0.1:9","model":"fixture","mcp":["fake"]});
    let server = json!({"command":fake,"timeout_s":1});
    let config = json!({"default":"a","allow_http":true,
        "mcp_servers":{"fake":server},"profiles":{"a":profile}});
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

    configure(
        dir,
        json!({"endpoint":peer.url,"model":"fixture","allow_http":true,
            "mcp":["fake"],"mcp_servers":{"fake":server},"policy":{"mcp":"allow"}}),
    );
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
#[ignore = "gap: G09 MCP visibility, listing deadlines and partial-output limits differ"]
fn an_answer_past_the_limit_is_saved_short_and_says_the_server_survives() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let (_, command) = fake_mcp(dir);
    let calls = json!([
        mcp(
            0,
            "huge",
            json!({"server":"fake","tool":"huge","arguments":{}})
        ),
        mcp(
            1,
            "after",
            json!({"server":"fake","tool":"echo","arguments":{}})
        ),
    ]);
    let peer = Peer::start(vec![response(&chat(Some(calls))), finished()]);
    let server = json!({"command":command});
    configure(
        dir,
        json!({"endpoint":peer.url,"model":"fixture","allow_http":true,
            "mcp":["fake"],"mcp_servers":{"fake":server},"policy":{"mcp":"allow"}}),
    );
    let mut run = turned(dir, "go");
    run.env("LH_TEST_MCP_OVERSIZED", "1");
    lh_testkit::succeeded(&crate::command::output(&mut run));
    let requests = peer.finish();
    let huge = tool_result(&requests[1], "huge");
    // The headline says output passed the limit, which would read as a
    // stopped tool: the note says what was kept and that it is still there.
    let head = "stopped: output passed 16 MiB";
    assert!(
        huge.starts_with("permanent: OutputLimit") && huge.contains(head),
        "{:.120}",
        huge
    );
    assert!(
        huge.contains("the server is still running"),
        "{:.200}",
        huge
    );
    assert!(huge.contains("xxxx"), "the start is kept");
    // And the server answers the next call.
    assert_eq!(tool_result(&requests[1], "after"), "exit 0\n\n{}");
}

#[test]
#[ignore = "gap: G09 MCP visibility, listing deadlines and partial-output limits differ"]
fn a_call_without_a_timeout_runs_for_the_servers_deadline() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let (log, command) = fake_mcp(dir);
    let call = |id: &str, timeout: Option<u32>| {
        let mut arguments = json!({"server":"fake","tool":"echo","arguments":{}});
        if let Some(timeout) = timeout {
            arguments["timeout"] = timeout.into();
        }
        json!([mcp(0, id, arguments)])
    };
    let bare = json!([mcp(0, "bare", json!({"server":"fake"}))]);
    let named = json!([mcp(0, "named", json!({"server":"fake","timeout":60}))]);
    let replies = [
        response(&chat(Some(bare))),
        finished(),
        response(&chat(Some(named))),
        finished(),
        response(&chat(Some(call("plain", None)))),
        finished(),
        response(&chat(Some(call("kept", Some(60))))),
        finished(),
    ];
    let peer = Peer::start(replies.into());
    let server = json!({"command":command,"timeout_s":2});
    configure(
        dir,
        json!({"endpoint":peer.url,"model":"fixture","allow_http":true,
            "mcp":["fake"],"mcp_servers":{"fake":server},"policy":{"mcp":"allow"}}),
    );
    for prompt in ["bare", "named", "plain", "kept"] {
        let mut run = turned(dir, prompt);
        // Listing moves the clock five seconds, past the server's two.
        run.env("LH_TEST_MCP_LIST_MS", "5000");
        lh_testkit::succeeded(&crate::command::output(&mut run));
    }
    let requests = peer.finish();
    let stopped = tool_result(&requests[1], "bare");
    assert!(stopped.starts_with("timed out"), "{stopped}");
    assert!(stopped.contains("time limit 2s"), "{stopped}");
    // A call that names its own deadline keeps it.
    let listed = tool_result(&requests[3], "named");
    assert!(listed.starts_with("exit 0\n"), "{listed}");
    assert!(listed.contains("echo: "), "{listed}");
    // A tool call that names no deadline runs for the server's two as well:
    // even its existence check is past them, so it never goes out.
    let plain = tool_result(&requests[5], "plain");
    assert!(plain.starts_with("timed out"), "{plain}");
    assert!(plain.contains("time limit 2s"), "{plain}");
    let kept = tool_result(&requests[7], "kept");
    assert_eq!(kept, "exit 0\n\n{}");
    // Only `kept` reached the server: the plain call never went out.
    let seen = fs::read_to_string(&log).unwrap();
    let calls = seen.matches(r#""method":"tools/call""#).count();
    assert_eq!(calls, 1, "{seen}");
}
