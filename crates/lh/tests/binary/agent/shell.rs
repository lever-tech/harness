#[test]
fn a_command_gets_lhs_environment_whole_and_never_the_key() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let shell = r#"sh -c 'printf "%s|%s|%s|%s" "$FIXTURE_KEY" "$OPENAI_API_KEY" "$HTTPS_PROXY" "$LH_SESSION_DIR"'"#;
    let calls = json!([call(0, "one", shell)]);
    let peer = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
    // The config lives in its own directory, so where the key command runs is
    // told apart from where lh runs and its commands follow.
    let conf = dir.join("conf");
    fs::create_dir(&conf).unwrap();
    let mut profile = lh_testkit::profile("fixture", &peer.url);
    profile["model"]["provider"]["allow_http"] = json!(true);
    profile["model"]["provider"]["api_key_command"] =
        json!("pwd > key-cwd; printf synthetic-fetched");
    profile["policy"] = allow();
    configure(&conf, profile);
    let mut command = lh(dir);
    for (name, value) in [
        ("FIXTURE_KEY", "synthetic-selected"),
        ("OPENAI_API_KEY", "synthetic-known"),
        ("HTTPS_PROXY", "http://127.0.0.1:9"),
        ("LH_SESSION_DIR", "/tmp/hijack"),
    ] {
        command.env(name, value);
    }
    let args = turn("conf/config", "./session", "fixture");
    assert_eq!(
        crate::command::output(command.args(args)).status.code(),
        Some(0)
    );
    // lh judges no variable: the command gets them all, and the key lh
    // fetched in none.
    let seen = b"synthetic-selected|synthetic-known|http://127.0.0.1:9|/tmp/hijack";
    assert_eq!(read(dir, "session/tool-0.bin"), seen);
    assert!(conf.join("key-cwd").is_file());
    assert!(!dir.join("key-cwd").exists());
    assert!(!logged(dir).contains("synthetic-fetched"));
    assert!(peer.finish()[0].head.contains("Bearer synthetic-fetched"));
}

#[test]
fn the_shell_runs_commands_and_the_key_command_stays_local() {
    // `echo` is no shell: it says the text back, unparsed. It is named
    // without a path, as the shell's program may be: PATH finds it.
    for (argv, command, expected) in [
        (
            json!(["echo", "said"]),
            "pwd; $HOME",
            "exit 0\n\nsaid pwd; $HOME\n",
        ),
        (
            json!(["echo"]),
            "-n x",
            "not run: a command must not start with \"-\"",
        ),
        (json!(["echo", "--"]), "-n x", "exit 0\n\n-- -n x\n"),
    ] {
        let calls = json!([call(0, "one", command)]);
        let replies = vec![response(&chat(Some(calls))), response(&chat(None))];
        let (tmp, peer) = fixture(
            replies,
            json!({"model":{"provider":{"api_key_command":"printf synthetic-local"}},
                "policy":{"shell":"allow"},"shells":lh_testkit::default_shell(lh_testkit::shell(&argv))}),
        );
        assert_eq!(run(tmp.path(), "fixture").status.code(), Some(0), "{argv}");
        let requests = peer.finish();
        // Through the shell, the key command would print its own text.
        let head = &requests[0].head;
        assert!(head.contains("Bearer synthetic-local"), "{argv}");
        let said = tool_result(&requests[1], "one");
        assert!(said.starts_with(expected), "{argv}: {said}");
    }
}
/// A shell that prints its identity, directory, fixed argument and literal
/// command instead of executing model text. Only the named POSIX shell runs.
fn probe(name: &str) -> Value {
    let script = "printf '%s|' \"$0\"; pwd; printf '[%s]' \"$@\"";
    json!(["/bin/sh", "-c", script, name, "fixed arg"])
}
/// What a probe named `name` prints, run with `command`: in `/`, where every
/// command starts, since only its shell says where it runs.
fn probed(name: &str, command: &str) -> String {
    format!("{name}|/\n[fixed arg][{command}]")
}
/// A real executable that delegates to the POSIX shell. A symlink to a shell
/// that dispatches on its own name (busybox) fails when the name changes.
fn shell_launcher(path: &Path) {
    script(path, "#!/bin/sh\nexec /bin/sh \"$@\"\n");
}
fn probes(ids: &[&str]) -> Vec<Vec<u8>> {
    let call = |id: &&str| json!([call(0, id, "probe")]);
    let turn = |id| [response(&chat(Some(call(id)))), response(&chat(None))];
    ids.iter().flat_map(turn).collect()
}
fn launched(replies: Vec<Vec<u8>>, shell: Value) -> (lh_testkit::TempDir, Peer) {
    let extra = json!({"shells":lh_testkit::default_shell(lh_testkit::shell(&shell)),"policy":{"shell":"allow"},
        "model":{"provider":{"api_key_command":"printf synthetic-key"}}});
    fixture(replies, extra)
}

#[test]
fn a_new_session_records_the_shells_it_resolved_where_lh_runs() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    for path in ["settings", "settings/bin"] {
        fs::create_dir(dir.join(path)).unwrap();
    }
    shell_launcher(&dir.join("settings/bin/launcher"));
    let calls = json!([call(0, "probe", "literal; $HOME")]);
    let peer = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
    let mut shell = probe("printed");
    // A program written with a `/` is the file of the directory the config
    // is written in, wherever lh runs: both are kept, resolved.
    shell[0] = json!("bin/launcher");
    let mut profile = lh_testkit::profile("fixture", &peer.url);
    profile["model"]["provider"]["allow_http"] = json!(true);
    profile["model"]["provider"]["api_key_command"] = json!("printf synthetic-key");
    profile["policy"] = json!({"shell": "allow"});
    profile["shells"] = lh_testkit::default_shell(lh_testkit::shell(&shell));
    configure(&dir.join("settings"), profile);
    let args = turn("settings/config", "./session", "inspect the launcher");
    lh_testkit::succeeded(&crate::command::output(lh(dir).args(args)));
    let log = log(dir);
    let program = log[0]["shells"][0]["launcher"][0].as_str().unwrap();
    let program = program.to_owned();
    assert!(
        Path::new(&program).ends_with("settings/bin/launcher"),
        "{program}"
    );
    assert_eq!(
        fs::canonicalize(&program).unwrap(),
        fs::canonicalize(dir.join("settings/bin/launcher")).unwrap()
    );
    shell[0] = json!(program);
    assert_eq!(log[0]["version"], lh_session::record::VERSION);
    assert_eq!(
        log[0]["shells"],
        json!([{"name": "shell", "launcher": shell}])
    );

    // Where lh ran is kept, for the shells that begin later.
    let ran = fs::canonicalize(log[0]["directory"].as_str().unwrap()).unwrap();
    assert_eq!(ran, fs::canonicalize(dir).unwrap());
    assert!(log[0]["created_ms"].is_u64());
    let expected = probed("printed", "literal; $HOME");
    assert_eq!(read(dir, "session/tool-0.bin"), expected.as_bytes());
    let requests = peer.stop();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].head.contains("Bearer synthetic-key"));
    let result = tool_result(&requests[1], "probe");
    assert_eq!(result, format!("exit 0\n\n{expected}"));
    assert_prefix_stable("chat_completions", &requests);
}

/// A change of a shell's line in the config never replaces what a session's
/// shell runs through: the line printed that once.
#[test]
fn a_saved_shell_controls_dash_validation_after_config_changes() {
    for allowed in [false, true] {
        let (mut saved, mut changed) = (probe("saved-dash"), probe("changed-dash"));
        let dashed = if allowed { &mut saved } else { &mut changed };
        dashed.as_array_mut().unwrap().push(json!("--"));
        let mut replies = probes(&["first"]);
        replies.push(response(&chat(Some(json!([call(0, "dash", "-n x")])))));
        replies.push(response(&chat(None)));
        let (tmp, peer) = launched(replies, saved.clone());
        let dir = tmp.path();
        lh_testkit::succeeded(&run(dir, "create"));
        let before = read(dir, "session/conversation.jsonl");
        let mut config = config_of(dir);
        config["profiles"]["fixture"]["shells"][0]["shell"] = lh_testkit::shell(&changed);
        write(&dir.join("config"), config);
        lh_testkit::succeeded(&run(dir, "dash after config edit"));
        assert!(read(dir, "session/conversation.jsonl").starts_with(&before));
        assert_eq!(log(dir)[0]["shells"][0]["launcher"], saved);
        let requests = peer.stop();
        assert_eq!(requests.len(), 4);
        let result = tool_result(&requests[3], "dash");
        if allowed {
            assert_eq!(result, "exit 0\n\nsaved-dash|/\n[fixed arg][--][-n x]");
        } else {
            let refused = "not run: a command must not start with \"-\"";
            assert!(result.starts_with(refused), "{result}");
        }
        assert_prefix_stable("chat_completions", &requests);
    }
}

/// A profile names its shells: each is a tool that runs through its own
/// launcher, what one stored the other reads, and no tool is `shell`.
#[test]
fn named_shells_run_through_their_own_launchers_and_share_what_is_stored() {
    let script = "printf 'two|%s|' \"$1\"; cat";
    let two = lh_testkit::shell(&json!(["/bin/sh", "-c", script, "two"]));
    let calls = json!([
        tool_call(
            0,
            "save",
            "one",
            json!({"command": "printf stored", "store": "out"})
        ),
        tool_call(1, "fed", "two", json!({"command": "probe", "read": "out"})),
        tool_call(2, "read", "two", json!({"read": "out"})),
        tool_call(3, "none", "shell", json!({"command": "true"})),
        tool_call(4, "denied", "two", json!({"command": "printf stored"})),
    ]);
    let replies = vec![response(&chat(Some(calls))), response(&chat(None))];
    let (tmp, peer) = fixture(
        replies,
        json!({
            "shells": [lh_testkit::shell_entry("one", lh_testkit::sh()), lh_testkit::shell_entry("two", two)],
            "policy": {"one": "allow", "two": {"probe.*": "allow", "printf.*": "deny"}},
        }),
    );
    run(tmp.path(), "go");

    let requests = peer.finish();
    let tools = lh_testkit::body(&requests[0])["tools"].clone();
    let names: Vec<_> = (tools.as_array().unwrap().iter())
        .map(|tool| tool["function"]["name"].clone())
        .collect();
    assert_eq!(names, ["one", "two"]);

    let result = |id: &str| tool_result(&requests[1], id);
    assert_eq!(
        result("save"),
        "exit 0\nstored as \"out\": 6 bytes, 0 lines"
    );
    assert_eq!(result("fed"), "exit 0\n\ntwo|probe|stored");

    // A stored output is read through any shell, without a process or a rule.
    assert_eq!(result("read"), "exit 0\n\nstored");
    assert_eq!(
        result("none"),
        r#"not run: unknown tool "shell"; the tools are one and two"#
    );

    // A rule is of the shell the call names: `one` allows what `two` denies.
    assert!(result("denied").starts_with("not run: denied by policy\n"));
}

/// A profile may say it has no shell. With no server and no profile to
/// start either, a request offers the model no tool, and a call it makes
/// all the same is answered as any call of a tool that is not there.
#[test]
fn a_profile_with_no_shell_offers_no_tool() {
    let calls = json!([tool_call(0, "any", "shell", json!({"command": "true"}))]);
    let replies = vec![response(&chat(Some(calls))), response(&chat(None))];
    let (tmp, peer) = fixture(replies, json!({"shells": []}));
    lh_testkit::succeeded(&run(tmp.path(), "go"));

    let requests = peer.finish();
    assert!(lh_testkit::body(&requests[0]).get("tools").is_none());
    assert_eq!(
        tool_result(&requests[1], "any"),
        r#"not run: unknown tool "shell"; there are no tools"#
    );
}

/// No `shell` is set, so the shipped default, bash, runs commands: dash would
/// read the command as one of its own options, and only bash sets
/// `BASH_VERSION`, where another shell prints an empty line.
#[test]
fn the_shipped_default_shell_is_bash_and_rejects_a_leading_dash() {
    if lh_testkit::bash().is_none() {
        eprintln!("skipped: bash not on PATH, so the default cannot run");
        return;
    }
    let tmp = lh_testkit::tempdir();
    let calls = json!([
        call(0, "one", "-n x"),
        call(1, "two", r#"echo "${BASH_VERSION:+bash}""#)
    ]);
    let peer = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
    let mut profile = lh_testkit::profile("fixture", &peer.url);
    profile["model"]["provider"]["allow_http"] = json!(true);
    profile["model"]["provider"]["api_key_command"] = json!("printf synthetic-local");
    profile["policy"] = json!({"shell": "allow"});
    write(&tmp.path().join("config"), lh_testkit::single(profile));
    assert_eq!(run(tmp.path(), "fixture").status.code(), Some(0));
    let requests = peer.finish();
    let said = tool_result(&requests[1], "one");
    let refused = "not run: a command must not start with \"-\"";
    assert!(said.starts_with(refused), "{said}");
    assert_eq!(tool_result(&requests[1], "two"), "exit 0\n\nbash\n");
}
#[test]
fn proxy_variables_count_only_with_proxy_env() {
    // Ignored by default: this proxy port is closed.
    let (tmp, peer) = fixture(vec![response(&chat(None))], json!({}));
    let mut direct = turned(tmp.path(), "fixture");
    direct.env("http_proxy", "http://127.0.0.1:9");
    assert_eq!(crate::command::output(&mut direct).status.code(), Some(0));
    assert!(peer.finish()[0].head.starts_with("POST / HTTP/1.1\r\n"));
    // With it, plain HTTP goes to the proxy, which is asked for the whole URL.
    // The origin is never looked up.
    let endpoint = "http://origin.invalid:8080/v1/chat";
    let (tmp, proxy) = fixture(
        vec![response(&chat(None))],
        json!({"model":{"provider":{"endpoint":endpoint,"proxy_env":true}}}),
    );
    let mut proxied = turned(tmp.path(), "fixture");
    proxied.env("http_proxy", &proxy.url).env("no_proxy", "");
    assert_eq!(crate::command::output(&mut proxied).status.code(), Some(0));
    let head = &proxy.finish()[0].head;
    let line = format!("POST {endpoint} HTTP/1.1\r\n");
    assert!(head.starts_with(&line), "{head}");
    assert!(head.contains("host: origin.invalid:8080\r\n"), "{head}");
}

fn signal(child: &std::process::Child, signal: libc::c_int) {
    // SAFETY: the child is not reaped, so its PID is still this fixture's.
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, signal) }, 0);
}
