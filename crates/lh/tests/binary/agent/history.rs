

#[test]
fn a_prompt_file_of_dash_is_stdin() {
    let (tmp, peer) = fixture(vec![response(&chat(None)); 2], json!({}));
    let dir = tmp.path();
    fs::write(dir.join("task.md"), "from a file").unwrap();
    fs::write(dir.join("piped"), "from stdin").unwrap();
    let piped = fs::File::open(dir.join("piped")).unwrap();
    let args = [
        "run",
        "--config",
        "config",
        "--session",
        "./s",
        "--prompt-file",
    ];
    lh_testkit::succeeded(&crate::command::output(lh(dir).args(args).arg("task.md")));
    let mut stdin = lh(dir);
    stdin.args(args).arg("-").stdin(piped);
    lh_testkit::succeeded(&crate::command::output(&mut stdin));
    let requests = peer.finish();
    let sent = |n: usize| String::from_utf8_lossy(&requests[n].body).into_owned();
    assert!(sent(0).contains("from a file") && sent(1).contains("from stdin"));
}

#[test]
fn a_config_edit_continues_the_session() {
    let calls = json!([call(0, "where", "pwd")]);
    let replies = [None, Some(calls), None].map(|calls| response(&chat(calls)));
    let (tmp, peer) = fixture(replies.into(), json!({"command_output_bytes":32768}));
    let dir = tmp.path();
    assert!(run_in(dir).status.success());
    let before = log(dir).len();
    // A config field no session records is not part of its identity, so the
    // edit continues the same log instead of failing.
    let mut config = config_of(dir);
    config["command_output_bytes"] = json!(4096);
    write(&dir.join("config"), config);
    assert!(run_in(dir).status.success());
    assert!(log(dir).len() > before, "the turn continued the log");
    assert_eq!(prompts(&crate::command::path(dir, "session")), 2);
    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    // A call still runs where lh runs, which is where the test started it.
    let root = dir.canonicalize().unwrap();
    let at = format!("exit 0\n\n{}\n", root.display());
    assert_eq!(tool_result(&requests[2], "where"), at);
}

/// A peer and a config that allows the fixtures' commands, in a fresh
/// directory; `extra` adds fields, and a null one removes the field.
fn fixture(replies: Vec<Vec<u8>>, extra: Value) -> (lh_testkit::TempDir, Peer) {
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(replies);
    let mut config = json!({"endpoint":peer.url,"model":"fixture",
        "allow_http":true,"policy":allow()});
    let config_map = config.as_object_mut().unwrap();
    config_map.extend(extra.as_object().unwrap().clone());
    let default_shell = config_map.get("shell").is_some_and(Value::is_null);
    config_map.retain(|_, value| !value.is_null());
    configure(tmp.path(), config);
    if default_shell {
        let mut config = config_of(tmp.path());
        config["profiles"]["fixture"]
            .as_object_mut()
            .unwrap()
            .remove("shell");
        write(&tmp.path().join("config"), config);
    }
    (tmp, peer)
}
fn kinds(output: &Output, kind: &str) -> usize {
    let downs: Vec<Value> = stdout(output)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    if kind == "dropped" {
        downs
            .iter()
            .filter(|down| {
                down["event"]["type"] == "live" && down["event"]["data"]["type"] == "dropped"
            })
            .count()
    } else {
        crate::command::printed(output)
            .iter()
            .filter(|record| record["type"] == kind)
            .count()
    }
}
fn answers(log: &[Value]) -> Vec<&Value> {
    log.iter()
        .filter(|r| r["message"]["role"] == "assistant")
        .collect()
}
fn cut(delta: Value) -> String {
    events(&[json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]})])
}
