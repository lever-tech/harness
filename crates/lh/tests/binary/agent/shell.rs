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
    configure(
        &conf,
        json!({"endpoint":peer.url,"model":"fixture","allow_http":true,
            "api_key_command":"pwd > key-cwd; printf synthetic-fetched","policy":allow()}),
    );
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
            json!({"api_key_command":"printf synthetic-local",
                "policy":{"shell":"allow"},"shell":lh_testkit::shell(&argv)}),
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
    let extra = json!({"shell":lh_testkit::shell(&shell),"policy":{"shell":"allow"},
        "api_key_command":"printf synthetic-key"});
    fixture(replies, extra)
}
/// An explicit source edit changes only the first JSON line; the existing
/// frame, provider state and every later log byte are kept verbatim.
fn edited_session_header(bytes: &[u8], edit: impl FnOnce(&mut Value)) -> Vec<u8> {
    let end = bytes.iter().position(|&b| b == b'\n').unwrap();
    let mut header: Value = serde_json::from_slice(&bytes[..end]).unwrap();
    edit(&mut header);
    let mut changed = serde_json::to_vec(&header).unwrap();
    changed.extend_from_slice(&bytes[end..]);
    changed
}

#[test]
fn a_new_session_records_the_shell_its_command_printed_where_lh_runs() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    for path in ["settings", "bin"] {
        fs::create_dir(dir.join(path)).unwrap();
    }
    shell_launcher(&dir.join("bin/launcher"));
    let calls = json!([call(0, "probe", "literal; $HOME")]);
    let peer = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
    let mut shell = probe("printed");
    // The command runs where lh runs, not where the config is: `$PWD` is
    // `dir`, and the shell expands it.
    let printed = lh_testkit::shell(&shell);
    let printed = printed
        .as_str()
        .unwrap()
        .replacen("'/bin/sh'", "\"$PWD/bin/launcher\"", 1);
    configure(
        &dir.join("settings"),
        json!({"endpoint":peer.url,"model":"fixture","allow_http":true,
            "api_key_command":"printf synthetic-key","policy":{"shell":"allow"},
            "shell":printed}),
    );
    let args = turn("settings/config", "./session", "inspect the launcher");
    lh_testkit::succeeded(&crate::command::output(lh(dir).args(args)));
    let log = log(dir);
    let program = log[0]["shell"][0].as_str().unwrap().to_owned();
    assert!(Path::new(&program).ends_with("bin/launcher"), "{program}");
    assert_eq!(
        fs::canonicalize(&program).unwrap(),
        fs::canonicalize(dir.join("bin/launcher")).unwrap()
    );
    shell[0] = json!(program);
    assert_eq!(log[0]["version"], lh_session::record::VERSION);
    assert_eq!(log[0]["shell"], shell);
    assert!(log[0].get("cwd").is_none(), "a session names no directory");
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

#[test]
#[ignore = "gap: G04 live owner retains its config, policy and environment across submissions"]
fn a_bare_saved_shell_program_is_looked_up_on_path_each_turn() {
    let mut shell = probe("bare");
    shell[0] = json!("fixture-launcher");
    let (tmp, peer) = launched(probes(&["first", "second"]), shell.clone());
    let dir = tmp.path();
    for bin in ["first-bin", "second-bin"] {
        fs::create_dir(dir.join(bin)).unwrap();
        shell_launcher(&dir.join(bin).join("fixture-launcher"));
    }
    let launch = |bin: &str, prompt: &str| {
        crate::command::output(turned(dir, prompt).env("PATH", dir.join(bin)))
    };
    lh_testkit::succeeded(&launch("first-bin", "first"));
    let before = read(dir, "session/conversation.jsonl");
    assert_eq!(log(dir)[0]["shell"], shell);
    // The first lookup result is gone. A saved absolute executable would
    // fail now, whereas the saved bare name resolves in this run's PATH.
    fs::remove_file(dir.join("first-bin/fixture-launcher")).unwrap();
    lh_testkit::succeeded(&launch("second-bin", "second"));
    assert!(read(dir, "session/conversation.jsonl").starts_with(&before));
    let requests = peer.stop();
    assert_eq!(requests.len(), 4);
    let expected = format!("exit 0\n\n{}", probed("bare", "probe"));
    for (request, id) in [(&requests[1], "first"), (&requests[3], "second")] {
        assert_eq!(tool_result(request, id), expected);
        assert!(request.head.contains("Bearer synthetic-key"));
    }
    assert_prefix_stable("chat_completions", &requests);
}

/// Config and profile changes never replace a session's saved shell; an
/// idle edit of the session's own header does, from the next turn.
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
        config["profiles"]["fixture"]["shell"] = lh_testkit::shell(&changed);
        write(&dir.join("config"), config);
        lh_testkit::succeeded(&run(dir, "dash after config edit"));
        assert!(read(dir, "session/conversation.jsonl").starts_with(&before));
        assert_eq!(log(dir)[0]["shell"], saved);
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

/// Invalid or legacy session headers, and a torn tail after one, are refused
/// as they are: never repaired, copied aside, or sent.
#[test]
#[ignore = "gap: G05 live external log/header edits are not reloaded or repaired as old authority did"]
fn invalid_saved_shells_refuse_without_changing_session_bytes() {
    let (tmp, peer) = fixture(
        vec![response(&chat(None)); 2],
        json!({"api_key_command":"printf synthetic-key"}),
    );
    let dir = tmp.path();
    lh_testkit::succeeded(&run(dir, "create"));
    let path = log_path(dir);
    let original = fs::read(&path).unwrap();
    let current = format!("expected: {}", ::lh_session::record::VERSION);
    for (name, shell, errors) in [
        ("missing", None, &["InvalidJson"][..]),
        ("empty", Some(json!([])), &["InvalidJson"]),
        (
            "relative",
            Some(json!(["./launcher", "arg"])),
            &["InvalidArgv"],
        ),
        (
            "legacy",
            None,
            &["UnsupportedVersion", "found: 9", &current],
        ),
    ] {
        let mut changed = edited_session_header(&original, |header| {
            let object = header.as_object_mut().unwrap();
            object.remove("shell");
            if let Some(shell) = shell {
                object.insert("shell".into(), shell);
            }
            if name == "legacy" {
                object.insert("version".into(), json!(9));
            }
        });
        if name == "legacy" {
            changed.extend_from_slice(b"{\"type\":\"message\"");
        }
        fs::write(&path, &changed).unwrap();
        let output = run(dir, "must not start");
        assert_eq!(output.status.code(), Some(1), "{name}: {output:?}");
        let stderr = stderr(&output);
        for error in errors {
            assert!(stderr.contains(error), "{name}: {stderr}");
        }
        assert_eq!(fs::read(&path).unwrap(), changed, "{name}");
        let copies = fs::read_dir(crate::command::path(dir, "session")).unwrap();
        let name = |entry: fs::DirEntry| entry.file_name().to_string_lossy().into_owned();
        assert!(
            copies
                .map(|e| name(e.unwrap()))
                .all(|n| !n.starts_with("damaged-"))
        );
    }
    let sent = peer.stop().len();
    assert_eq!(sent, 1, "invalid headers never reach the provider");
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
    let config = json!({"endpoint":peer.url,"model":"fixture","allow_http":true,
        "api_key_command":"printf synthetic-local","policy":{"shell":"allow"}});
    write(&tmp.path().join("config"), lh_testkit::config(config));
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
        json!({"endpoint":endpoint,"proxy_env":true}),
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
