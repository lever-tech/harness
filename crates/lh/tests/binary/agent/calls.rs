#[test]
fn ask_deny_and_unanswerable_calls_never_execute() {
    std::thread::scope(|scope| {
        for wire in WIRES {
            for mode in ["ask", "deny", "duplicate", "partial"] {
                scope.spawn(move || {
                    let unsafe_call = "sh -c 'printf unsafe > marker'";
                    let mut calls =
                        json!([call(0, "one", unsafe_call), call(1, "two", unsafe_call)]);
                    if mode == "duplicate" {
                        calls[1]["id"] = "one".into();
                    }
                    let mut body = stream(wire, Some(calls));
                    if mode == "partial" {
                        body.truncate(body.rfind("data: ").unwrap());
                    }
                    let mut replies = vec![response(&body)];
                    if mode == "deny" {
                        replies.push(response(&stream(wire, None)));
                    }
                    let policy = match mode {
                        "ask" => Value::Null,
                        "deny" => json!({"shell": {"sh -c.*": "deny"}}),
                        _ => allow(),
                    };
                    let (tmp, peer) =
                        fixture(replies, json!({"model":{"provider":{"wire":wire}},"policy":policy}));
                    let output = run(tmp.path(), "fixture");
                    let expected = match mode {
                        "ask" => 4,
                        "deny" => 0,
                        _ => 1,
                    };
                    assert_eq!(
                        output.status.code(),
                        Some(expected),
                        "{wire}/{mode}: {}",
                        stderr(&output)
                    );
                    assert!(!tmp.path().join("marker").exists());
                    let requests = peer.finish();
                    let log = logged(tmp.path());
                    if mode == "ask" || mode == "deny" {
                        assert!(log.contains(&format!(r#""decision":"{mode}""#)), "{log}");
                    }
                    if mode == "deny" {
                        // The model hears why, and no one is asked to override it.
                        let body = String::from_utf8_lossy(&requests[1].body);
                        assert!(body.contains("not run: denied by policy"), "{body}");
                    }
                    if mode == "ask" {
                        assert!(log.contains(r#""reason":"approval_required""#));
                    }
                    if mode == "partial" {
                        assert!(!log.contains("tool_calls"));
                    }
                });
            }
        }
    });
}
#[test]
fn calls_that_cannot_run_are_answered_and_the_turn_goes_on() {
    std::thread::scope(|scope| {
        for wire in WIRES {
            scope.spawn(move || {
                let mut calls = vec![
                    call(0, "runs", "sh -c 'printf ran > marker'"),
                    call(1, "json", "pwd"),
                    call(2, "tool", "pwd"),
                    call(3, "fields", "pwd"),
                    call(4, "slow", "sleep 600"),
                ];
                calls[1]["function"]["arguments"] = r#"{"command":"pwd""#.into();
                calls[2]["function"]["name"] = "edit".into();
                calls[3]["function"]["arguments"] = r#"{"command":"pwd","dir":"."}"#.into();
                // The command moves its clock past its limit, then waits for good. It
                // starts no process after the move, so none can miss the stop signal.
                let slow = r#"sh -c 'echo 1000 > "$LH_CLOCK"; exec sleep 600'"#;
                calls[4]["function"]["arguments"] =
                    json!({"command":slow,"timeout":1}).to_string().into();
                calls.extend((5..16).map(|i| call(i, &format!("extra-{i}"), "true")));
                let replies = vec![
                    response(&stream(wire, Some(Value::Array(calls)))),
                    response(&stream(wire, None)),
                    response(&stream(wire, None)),
                ];
                let (tmp, peer) = fixture(replies, json!({"model":{"provider":{"wire":wire}}}));
                let output = run(tmp.path(), "fixture");
                assert!(output.status.success(), "{wire}: {}", stderr(&output));
                assert_eq!(read(tmp.path(), "marker"), b"ran");
                let output = run_in(tmp.path());
                assert!(output.status.success(), "{wire}: {}", stderr(&output));
                let requests = peer.finish();
                assert_eq!(requests.len(), 3, "{wire}");
                let items = items(&requests[1]);
                let result = |id: &str| {
                    tool_result(&requests[1], id)
                        .lines()
                        .next()
                        .unwrap()
                        .to_owned()
                };
                let sent: Vec<_> = match wire {
                    "chat_completions" => {
                        let reply = items.iter().find(|i| i["tool_calls"].is_array()).unwrap();
                        let calls = reply["tool_calls"].as_array().unwrap().iter();
                        calls.map(|c| c["function"]["arguments"].clone()).collect()
                    }
                    "openai_responses" => {
                        let calls = items.iter().filter(|i| i["type"] == "function_call");
                        calls.map(|c| c["arguments"].clone()).collect()
                    }
                    _ => {
                        let calls = items.iter().filter(|i| i["type"] == "tool_use");
                        calls.map(|c| c["input"].to_string().into()).collect()
                    }
                };
                assert_eq!(sent[1], "{}", "{wire}");
                assert_eq!(sent[3], r#"{"command":"pwd","dir":"."}"#, "{wire}");
                assert_eq!(result("runs"), "exit 0", "{wire}");
                assert_eq!(
                    result("json"),
                    "not run: the arguments are not valid JSON (EOF while parsing an object at line 1 \
                     column 16), so they were replaced with {}. They were: \"{\\\"command\\\":\\\"pwd\\\"\"",
                    "{wire}"
                );
                assert_eq!(
                    result("tool"),
                    r#"not run: unknown tool "edit"; the only tool is shell"#
                );
                assert_eq!(
                    result("fields"),
                    r#"not run: unknown argument "dir"; the arguments are ["command", "timeout", "read", "load", "store"]"#
                );
                assert_eq!(result("slow"), "timed out", "{wire}");
                assert_eq!(result("extra-15"), "exit 0", "{wire}");
                let invalid = (log(tmp.path()).iter())
                    .filter(|r| r["message"]["result"]["reason"] == "invalid")
                    .count();
                assert_eq!(invalid, 3, "{wire}");
            });
        }
    });
}
/// The decisions of a session's policy records, with their rules.
fn decisions(dir: &Path, session: &str) -> Vec<(Value, Value)> {
    let path = crate::command::path(dir, &format!("{session}/conversation.jsonl"));
    let policies = records(&path)
        .into_iter()
        .filter(|record| record["type"] == "policy");
    policies
        .map(|record| (record["decision"].clone(), record["rule"].clone()))
        .collect()
}
#[test]
fn named_outputs_feed_later_calls_and_outlive_the_run() {
    let shell = |index, id: &str, arguments: Value| tool_call(index, id, "shell", arguments);
    let first = json!([
        shell(
            0,
            "save",
            json!({"command":"sh -c 'echo b; echo a'","store":"list"})
        ),
        shell(1, "read", json!({"command":"cat","read":"list"})),
        shell(2, "missing", json!({"command":"cat","read":"nope"})),
        // A call that does not run still takes the name.
        shell(
            3,
            "invalid",
            json!({"command":"true","store":"list","timeout":0})
        ),
        shell(4, "gone", json!({"command":"cat","read":"list"})),
        shell(5, "number", json!({"command":"cat","read":"0"})),
        shell(6, "digits", json!({"command":"true","store":"12"})),
        shell(7, "kept", json!({"command":"printf kept","store":"kept"})),
        shell(8, "listed", json!({"read":"/"})),
    ]);
    let second = json!([shell(0, "resumed", json!({"command":"cat","read":"kept"}))]);
    let replies = [Some(first), None, Some(second), None];
    let (tmp, peer) = fixture(
        replies.map(|calls| response(&chat(calls))).into(),
        json!({}),
    );
    lh_testkit::succeeded(&run(tmp.path(), "first"));
    lh_testkit::succeeded(&run(tmp.path(), "second"));
    let requests = peer.finish();
    let result = |request: usize, id: &str| tool_result(&requests[request], id);
    assert_eq!(
        result(1, "save"),
        "exit 0\nstored as \"list\": 4 bytes, 2 lines"
    );
    assert_eq!(result(1, "read"), "exit 0\n\nb\na\n");
    assert_eq!(
        result(1, "missing"),
        r#"not run: nothing is named "nope": read takes a stored name, the number of a call that produced a value, an attachment's name, MOUNT/PATH, /chat or /chat/N; / lists them"#
    );
    assert!(result(1, "invalid").starts_with("not run: timeout"));
    assert_eq!(
        result(1, "gone"),
        r#"not run: "list" holds nothing: the call of this reply that was to store it produced no value"#
    );
    assert_eq!(result(1, "number"), "exit 0\n\nb\na\n");
    assert_eq!(
        result(1, "digits"),
        r#"not run: store must not be only digits: numbers already name outputs, not "12""#
    );
    assert_eq!(result(3, "resumed"), "exit 0\n\nkept");

    // Everything a load can name, as it was when the list was asked for:
    // "list" was refused by the invalid call above, so it is omitted.
    let listed = [
        r#"0  4 bytes, 2 lines  shell {"command":"sh -c 'echo b; echo a'","store":"list"}"#,
        r#"1  4 bytes, 2 lines  shell {"command":"cat","read":"list"}"#,
        r#"5  4 bytes, 2 lines  shell {"command":"cat","read":"0"}"#,
        r#"7  4 bytes, 0 lines  shell {"command":"printf kept","store":"kept"}"#,
        "kept  4 bytes, 0 lines",
        "/chat  the conversation, cut to fit; /chat/N  turn N whole",
        "/log  session log (JSONL)",
    ];
    assert_eq!(
        result(1, "listed"),
        format!("exit 0\n\n{}\n", listed.join("\n"))
    );
}
#[test]
fn a_rule_sees_stdin_as_a_redirect() {
    let calls = json!([
        tool_call(
            0,
            "save",
            "shell",
            json!({"command":"printf x","store":"list"})
        ),
        tool_call(1, "plain", "shell", json!({"command":"cat"})),
        tool_call(2, "fed", "shell", json!({"command":"cat","read":"list"})),
    ]);
    let safe = "(printf|cat)( [^;&|<>$`()\\n]*)?";
    let (tmp, peer) = fixture(
        vec![response(&chat(Some(calls))), response(&chat(None))],
        json!({"policy":{"shell":{safe:"allow", "cat < \"list\"":"deny"}}}),
    );
    lh_testkit::succeeded(&run(tmp.path(), "go"));
    peer.finish();
    let decided: Vec<_> = decisions(tmp.path(), "session")
        .into_iter()
        .map(|d| d.0)
        .collect();
    assert_eq!(decided, ["allow", "allow", "deny"]);
}
#[test]
fn load_reads_mounted_files_and_mcp_takes_its_arguments_from_one() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let (_, command) = fake_mcp(dir);
    let skill = "---\ndescription: Says\n  hello.\n---\nSay hello.\n";
    fs::create_dir_all(dir.join("skills/greet")).unwrap();
    fs::write(dir.join("skills/greet/SKILL.md"), skill).unwrap();
    fs::write(dir.join("skills/args.json"), r#"{"text":"from a file"}"#).unwrap();
    fs::write(dir.join("skills/big.json"), vec![b' '; (16 << 20) + 1]).unwrap();
    let echo = |load: &str| json!({"server":"fake","tool":"echo","from":load});
    let calls = json!([
        tool_call(
            0,
            "skill",
            "shell",
            json!({"command":"cat","read":"skills/greet/SKILL.md"})
        ),
        tool_call(
            1,
            "unmounted",
            "shell",
            json!({"command":"cat","read":"other/x"})
        ),
        tool_call(
            2,
            "absent",
            "shell",
            json!({"command":"cat","read":"skills/none"})
        ),
        tool_call(
            3,
            "save",
            "shell",
            json!({"command":r#"printf '{"text":"stored"}'"#,"store":"args"})
        ),
        mcp(4, "stored", echo("args")),
        mcp(5, "mounted", echo("skills/args.json")),
        mcp(6, "text", echo("skills/greet/SKILL.md")),
        mcp(7, "big", echo("skills/big.json")),
        tool_call(8, "mount", "shell", json!({"read":"skills/"})),
        tool_call(9, "directory", "shell", json!({"read":"skills/greet"})),
        tool_call(
            10,
            "counted",
            "shell",
            json!({"command":"grep -v ^[0-9]","read":"/"})
        ),
    ]);
    let peer = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
    // A rule sees what a call loads by name, never its contents.
    let policy = json!({"shell":"allow","mcp":{r#"fake echo < "[^"]*""#:"allow"}});
    let mut profile = lh_testkit::profile("fixture", &peer.url);
    profile["model"]["provider"]["allow_http"] = json!(true);
    profile["policy"] = policy;
    profile["mounts"] = json!({"skills": "skills"});
    profile["mcp"] = json!(["servers/fake"]);
    configure_servers(dir, profile, json!({"fake": {"command": command}}));
    lh_testkit::succeeded(&run(dir, "go"));
    let requests = peer.finish();
    // The skill is listed in the shell tool's description.
    let body = String::from_utf8_lossy(&requests[0].body);
    assert!(
        body.contains("- skills/greet/SKILL.md: Says hello."),
        "{body}"
    );
    let result = |id| tool_result(&requests[1], id);
    assert_eq!(result("skill"), format!("exit 0\n\n{skill}"));

    // A directory loads as the list of what is in it, and the root as the
    // list of everything: values like any other.
    assert_eq!(
        result("mount"),
        "exit 0\n\nargs.json  22 bytes\nbig.json  16777217 bytes\ngreet/\n"
    );
    assert_eq!(result("directory"), "exit 0\n\nSKILL.md  46 bytes\n");
    assert_eq!(
        result("counted"),
        "exit 0\n\nargs  17 bytes, 0 lines\nskills/\n/chat  the conversation, cut to fit; /chat/N  turn N whole\n/log  session log (JSONL)\n"
    );
    assert_eq!(
        result("unmounted"),
        r#"not run: nothing is mounted as "other" here; the mounts are skills"#
    );
    let absent = result("absent");
    assert!(
        absent.starts_with("not run: FileNotFound: ")
            && absent.contains(r#"cannot read "skills/none""#)
            && absent.contains("path: ~/skills/none"),
        "{absent}"
    );
    for (id, arguments) in [("stored", "stored"), ("mounted", "from a file")] {
        let echoed = result(id);
        let text = format!(r#"{{"text":"{arguments}"}}"#);
        assert!(
            echoed.starts_with("exit 0\n") && echoed.contains(&text),
            "{echoed}"
        );
    }
    assert_eq!(
        result("text"),
        r#"not run: InvalidArguments: "skills/greet/SKILL.md" must hold the arguments as one JSON object"#
    );
    // Arguments are read whole, so at most an output's 16 MiB.
    assert_eq!(
        result("big"),
        r#"not run: ValueLimit: cannot read "skills/big.json""#
    );

    let logged = logged(dir);
    let call = r#""mcp":{"server":"fake","tool":"echo","load":"args"}"#;
    assert!(logged.contains(call), "{logged}");
}
#[test]
fn invalid_configuration_and_cli_do_not_create_sessions() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    for (field, value, expected) in [
        (
            "unknown",
            json!(true),
            "lh: InvalidConfig: unknown field `unknown`",
        ),
        (
            "environment",
            json!(["/bin/sh", "-c"]),
            "lh: InvalidConfig: unknown field `environment`",
        ),
        // A shell's command is argv: text is no launcher.
        ("shells", json!([{"shell": {"command": " "}, "name": "shell"}]), "lh: InvalidConfig"),
        // A shell's name is its tool's, and `mcp` is another tool's.
        (
            "shells",
            json!([{"shell": {"command": ["/bin/sh", "-c"]}, "name": "mcp"}]),
            "lh: InvalidShellName",
        ),
        // The directory a shell runs in is not empty.
        (
            "shells",
            json!([{"shell": {"command": ["/bin/sh", "-c"], "cwd": ""}, "name": "shell"}]),
            "lh: InvalidConfig",
        ),
    ] {
        let mut profile = lh_testkit::profile("fixture", "http://127.0.0.1:1");
        profile[field] = value;
        configure(dir, profile);
        let result = run(dir, "x");
        assert_eq!(result.status.code(), Some(1), "{field}");
        assert!(!crate::command::path(dir, "session").exists());
        let stderr = stderr(&result);
        assert!(
            stderr.starts_with(&format!(
                "lh: SessionNotCreated: {}",
                expected.strip_prefix("lh: ").unwrap()
            )),
            "{stderr}"
        );
        if field != "unknown" {
            continue;
        }
        let failed: Value = serde_json::from_str(stdout(&result).trim()).unwrap();
        assert_eq!(failed["type"], "end", "{failed}");
        assert_eq!(failed["outcome"], "failed", "{failed}");
        let detail = failed["error"]["message"].as_str().unwrap();
        assert!(
            detail.starts_with(expected.strip_prefix("lh: ").unwrap()),
            "{detail}"
        );
        assert!(detail.contains("path: ~/config"), "{detail}");
        assert!(detail.contains("line: 1, column "), "{detail}");
        assert!(
            stderr.contains("unknown field `unknown`") && stderr.contains("allowed fields:"),
            "{stderr}"
        );
        assert!(
            !stderr.contains("  at: "),
            "only LH_DEBUG shows where in lh: {stderr}"
        );
    }
    let help = |args: &[&str]| crate::command::output(lh(dir).args(args)).status.code();
    assert_eq!(help(&["--help", "--json"]), Some(2));
    assert_eq!(help(&["--help"]), Some(0));
}
fn script(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}
#[test]
fn a_program_rule_decides_each_call_and_its_reason_reaches_the_model() {
    let calls = json!([call(0, "one", "printf ok"), call(1, "two", "rm -rf x")]);
    let ask = json!([call(0, "three", "touch ran")]);
    let peer = Peer::start(vec![
        response(&chat(Some(calls))),
        response(&chat(None)),
        response(&chat(Some(ask))),
    ]);
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let mut profile = lh_testkit::profile("fixture", &peer.url);
    profile["model"]["provider"]["allow_http"] = json!(true);
    profile["model"]["provider"]["api_key_command"] = json!("printf synthetic-held");
    profile["policy"] = json!({"shell": {"(?s).*": ["./judge"]}});
    configure(dir, profile);
    script(
        &dir.join("judge"),
        r#"#!/bin/sh
input=$(cat)
[ "$FIXTURE_API_KEY" = synthetic-named ] || exit 1
case $input in *'"profile":"fixture"'*) ;; *) exit 1;; esac
case $input in *'"text":"rm '*) echo '  no removing here  ' >&2; exit 2;; esac
case $input in *'"text":"touch '*) exit 1;; esac
exit 0
"#,
    );
    let mut first = turned(dir, "fixture");
    first.env("FIXTURE_API_KEY", "synthetic-named");
    lh_testkit::succeeded(&crate::command::output(&mut first));
    assert_eq!(
        decisions(dir, "session"),
        [(json!("allow"), json!(1)), (json!("deny"), json!(1))]
    );

    // A separate session on the same owner keeps that owner's configuration.
    // Use the real new-session invocation, not a filesystem label.
    let output = crate::command::output(
        lh(dir)
            .args(["run", "--state-dir"])
            .arg(dir.join("daemon"))
            .args(["--session", "new", "--prompt", "ask"]),
    );
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert!(!dir.join("ran").exists());
    let stderr = stderr(&output);
    let id = stderr
        .lines()
        .find_map(|line| line.strip_prefix("session "))
        .unwrap();
    let log = records(&dir.join("daemon/sessions").join(id).join("log.jsonl"));
    let asked: Vec<_> = log.iter().filter(|r| r["type"] == "policy").collect();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["decision"], "ask");
    let why = asked[0]["why"].as_str().unwrap();
    assert!(
        why.starts_with(r#"shell rule 1 "(?s).*": program"#),
        "{why}"
    );

    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    assert!(tool_result(&requests[1], "one").starts_with("exit 0\n"));
    let denied = tool_result(&requests[1], "two");
    assert!(
        denied.starts_with("not run: denied by policy: no removing here\n"),
        "{denied}"
    );
}
/// `--auto` promotes what policy asks about to allow, while keeping explicit
/// `deny` rules enforced.
#[test]
fn auto_keeps_policy_deny_and_promotes_ask() {
    let calls = json!([call(0, "blocked", "touch denied")]);
    let replies = vec![response(&chat(Some(calls))), response(&chat(None))];
    let (tmp, peer) = fixture(replies, json!({"policy":{"shell":{"touch .*":"deny"}}}));
    lh_testkit::succeeded(&run_with(tmp.path(), "go", &["--auto"]));
    let denied = tool_result(&peer.finish()[1], "blocked");
    assert!(
        denied.starts_with("not run: denied by policy"),
        "deny rule must stay enforced under --auto: {denied}"
    );
    assert!(!tmp.path().join("denied").exists());
    let last = log(tmp.path()).into_iter().rfind(|r| r["type"] == "policy");
    let last = last.unwrap();
    assert_eq!(last["decision"], json!("deny"), "{last}");
    assert_eq!(last["rule"], json!(1), "{last}");

    let calls = json!([call(0, "ran", "touch made")]);
    let replies = vec![response(&chat(Some(calls))), response(&chat(None))];
    let (tmp, peer) = fixture(replies, json!({"policy":{"shell":{"touch .*":"ask"}}}));
    lh_testkit::succeeded(&run_with(tmp.path(), "go", &["--auto"]));
    assert_eq!(tool_result(&peer.finish()[1], "ran"), "exit 0");
    assert!(tmp.path().join("made").exists());
    let last = log(tmp.path()).into_iter().rfind(|r| r["type"] == "policy");
    let last = last.unwrap();
    assert_eq!(last["decision"], json!("allow"), "{last}");
    assert_eq!(last["rule"], json!(1), "{last}");
    assert!(
        last["why"]
            .as_str()
            .is_some_and(|why| why.contains("allowed by --auto")),
        "{last}"
    );
}

#[test]
fn policy_check_names_the_rule_that_decides() {
    let tmp = lh_testkit::tempdir();
    // As text: rules apply in the file's order, which a JSON map would sort.
    let config = r#"{"default": "a",
        "profiles": {
            "a": {"model": {"id":"fixture","provider":{"endpoint":"http://127.0.0.1:9"}}, "policy":"policies/careful"},
            "b": {"model": {"id":"fixture","provider":{"endpoint":"http://127.0.0.1:9"}}, "policy":{"shell":"allow"}}
        },
        "policies": {"careful": {
            "shell": {
                "git.*": "ask",
                "(pwd|git status)( [^;&|<>$`()\\n]*)?": "allow",
                "git push.*": "deny",
                "make( .*)?": ["./judge", "--strict"]
            },
            "mcp": {"files (read|list)": "allow"}
        }}}"#;
    fs::write(tmp.path().join("config"), config).unwrap();
    let check = |args: &[&str]| {
        let mut command = lh(tmp.path());
        command.args(["policy", "check", "--json", "--config", "config"]);
        let output = crate::command::output(command.args(args));
        let report = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
        (output.status.code().unwrap(), report)
    };
    let safe = r"(pwd|git status)( [^;&|<>$`()\n]*)?";
    // The last rule that matches the whole text decides; none asks.
    for (tool, text, exit, decision, rule) in [
        ("shell", "pwd", 0, "allow", Some((2, safe))),
        ("shell", "git status --short", 0, "allow", Some((2, safe))),
        (
            "shell",
            "git status; rm -rf ~",
            4,
            "ask",
            Some((1, "git.*")),
        ),
        (
            "shell",
            "git push origin",
            3,
            "deny",
            Some((3, "git push.*")),
        ),
        ("shell", "pwd\nrm x", 4, "ask", None),
        ("shell", "xpwd", 4, "ask", None),
        ("shell", "ls", 4, "ask", None),
        (
            "mcp",
            "files read",
            0,
            "allow",
            Some((1, "files (read|list)")),
        ),
        ("mcp", "files reader", 4, "ask", None),
    ] {
        let mut expected = json!({"version":1,"type":"policy","source":"config",
            "profile":"a","tool":tool,"decision":decision});
        if let Some((number, regex)) = rule {
            expected["rule"] = json!(number);
            expected["regex"] = json!(regex);
        }
        assert_eq!(check(&[tool, text]), (exit, expected), "{text:?}");
    }
    // A program rule decides only in a turn; its path is the config's.
    let (code, report) = check(&["shell", "make test"]);
    assert_eq!(code, 4);
    let decided = (&report["decision"], &report["rule"]);
    assert_eq!(decided, (&json!("program"), &json!(4)));
    let judge = tmp.path().join("judge");
    assert_eq!(report["program"], json!([judge, "--strict"]));
    // A profile's policy replaces the file's whole: one action for every call.
    let report = json!({"version":1,"type":"policy","source":"config","profile":"b",
        "tool":"shell","decision":"allow","rule":1});
    assert_eq!(check(&["--profile", "b", "shell", "git push"]), (0, report));
    let (_, report) = check(&["--profile", "b", "mcp", "files read"]);
    assert_eq!(report["decision"], "ask");
    // An `agent` call's text is the child's profile; no rule here asks.
    let (_, report) = check(&["agent", "b"]);
    assert_eq!([&report["tool"], &report["decision"]], ["agent", "ask"]);
    // A tool lh does not have fails by name.
    let args = ["policy", "check", "--config", "config", "browser", "a"];
    let output = crate::command::output(lh(tmp.path()).args(args));
    assert_eq!(output.status.code(), Some(1));
    let stderr = stderr(&output);
    let names = stderr.contains("UnknownTool") && stderr.contains("shell, mcp, agent");
    assert!(names, "{stderr}");
}
