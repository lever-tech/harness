#[test]
#[ignore = "gap: G04 live owner retains its config, policy and environment across submissions"]
fn closed_stops_continue_with_fresh_policy_and_credentials_not_old_authority() {
    let ids = ["one", "two", "three", "four"];
    let mut replies: Vec<_> = (ids.iter().zip("xyzw".chars()))
        .map(|(id, c)| json!([call(0, id, &format!("sh -c 'printf {c} >> counter'"))]))
        .map(|calls| response(&chat(Some(calls))))
        .collect();
    replies.push(response(&chat(None)));
    let (tmp, peer) = fixture(
        replies,
        json!({"policy":{"shell":{"sh -c 'printf x >> counter'": "allow"}},
            "api_key_command":"printenv FIRST_SYNTHETIC_KEY"}),
    );
    let dir = tmp.path();
    let mut first = turned(dir, "one");
    first.env("FIRST_SYNTHETIC_KEY", "synthetic-first");
    assert_eq!(crate::command::output(&mut first).status.code(), Some(4));
    let mut config = config_of(dir);
    config["profiles"]["fixture"]["api_key_command"] = "printenv SECOND_SYNTHETIC_KEY".into();
    let deny = json!({"shell": {"sh -c.*": "deny"}});
    for (policy, expected) in [(json!({}), 4), (deny, 0)] {
        config["policy"] = policy;
        write(&dir.join("config"), &config);
        let mut next = turned(dir, "new message");
        let result = crate::command::output(next.env("SECOND_SYNTHETIC_KEY", "synthetic-second"));
        assert_eq!(result.status.code(), Some(expected), "{}", stderr(&result));
        assert_eq!(read(dir, "counter"), b"x");
    }
    let requests = peer.finish();
    // The first run makes two requests under the original key; every later
    // request uses the freshly configured key.
    for (n, request) in requests.iter().enumerate() {
        let key = if n < 2 {
            "synthetic-first"
        } else {
            "synthetic-second"
        };
        assert!(request.head.contains(&format!("Bearer {key}")), "{n}");
    }
    assert_eq!(prompts(&crate::command::path(dir, "session")), 3);
    let log = logged(dir);
    assert!(!log.contains("synthetic-first") && !log.contains("synthetic-second"));
}

/// Responses' reasoning goes back only to the model that wrote it; Claude's
/// API keeps what another model can read, but thinking goes back only while
/// the prefix before it, system message included, is unchanged.
#[test]
#[ignore = "gap: G04 live owner retains its config, policy and environment across submissions"]
fn a_run_never_guesses_a_profile_for_a_session() {
    let (tmp, peer) = fixture(vec![response(&chat(None)); 2], json!({}));
    let dir = tmp.path();
    assert!(run(dir, "first").status.success());
    // The session's profile is gone: `run` names the problem, not another key.
    let mut config = config_of(dir);
    let profile = config["profiles"]["fixture"].take();
    config["profiles"] = json!({"renamed": profile, "spare": profile});
    write(&dir.join("config"), &config);
    let result = run(dir, "second");
    assert_eq!(result.status.code(), Some(1));
    assert!(
        stderr(&result).contains("UnknownProfile"),
        "{}",
        stderr(&result)
    );
    lh_testkit::succeeded(&run_with(dir, "second", &["--profile", "renamed"]));
    assert_eq!(peer.finish().len(), 2);
}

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

#[test]
#[ignore = "gap: G05 live external log/header edits are not reloaded or repaired as old authority did"]
fn damaged_history_is_never_repaired_or_executed() {
    for damage in ["interior", "wrong_result_id", "policy"] {
        let calls = json!([call(0, "old", "sh -c 'printf x >> counter'")]);
        let (tmp, peer) = fixture(vec![response(&chat(Some(calls))); 2], json!({}));
        let dir = tmp.path();
        assert_eq!(run_in(dir).status.code(), Some(1));
        peer.finish();
        let path = log_path(dir);
        let mut values = log(dir);
        match damage {
            "wrong_result_id" => {
                let tool = values.iter_mut().find(|r| r["message"]["role"] == "tool");
                tool.unwrap()["message"]["tool_call_id"] = "other".into();
            }
            "policy" => {
                let policy = values.iter_mut().find(|r| r["type"] == "policy");
                policy.unwrap()["command"] = "different".into();
            }
            _ => {}
        }
        write_records(&path, &values);
        if damage == "interior" {
            let text = logged(dir).replacen('\n', "\n{bad}\n", 1);
            fs::write(&path, text).unwrap();
        }
        let damaged = fs::read(&path).unwrap();
        let result = run_in(dir);
        assert_eq!(result.status.code(), Some(1), "{damage}");
        let stderr = stderr(&result);
        if damage == "interior" {
            assert!(stderr.starts_with("lh: InvalidJson"), "{stderr}");
        }
        assert!(!stderr.contains("Transport"));
        assert_eq!(fs::read(&path).unwrap(), damaged, "{damage}");
        assert_eq!(read(dir, "counter"), b"x", "{damage}");
    }
}

#[test]
#[ignore = "gap: G05 live external log/header edits are not reloaded or repaired as old authority did"]
fn opaque_replay_must_agree_with_normalized_history_before_appending() {
    let (tmp, peer) = fixture(
        vec![response(&responses(None))],
        json!({"wire":"openai_responses","policy":null}),
    );
    let dir = tmp.path();
    assert!(run_in(dir).status.success());
    peer.finish();
    let original = log(dir);
    for damage in ["text", "extra", "wire", "calls", "instructions"] {
        let mut damaged = original.clone();
        let reply = damaged
            .iter_mut()
            .find(|r| r["message"]["role"] == "assistant");
        let message = &mut reply.unwrap()["message"];
        let state = &mut message["provider_state"];
        match damage {
            "text" => message["content"] = "forged text".into(),
            "extra" => state["extra"] = true.into(),
            "wire" => state["wire"] = "chat_completions".into(),
            "calls" => {
                message["tool_calls"] = json!([{ "id":"injected", "type":"function", "function":{"name":"shell","arguments":"{\"command\":\"printf unsafe > counter\",\"cwd\":\".\"}"}}])
            }
            _ => state["output"][1]["role"] = "system".into(),
        }
        write_records(&log_path(dir), &damaged);
        let before = read(dir, "session/conversation.jsonl");
        assert_eq!(run_in(dir).status.code(), Some(1), "{damage}");
        assert_eq!(read(dir, "session/conversation.jsonl"), before);
        assert!(!dir.join("counter").exists());
    }
}

#[test]
#[ignore = "gap: G05 live external log/header edits are not reloaded or repaired as old authority did"]
fn duplicate_call_ids_and_artifact_collisions_never_repeat_or_overwrite() {
    for collision in [false, true] {
        let counter = "sh -c 'printf x >> counter'";
        let id = if collision { "new" } else { "old" };
        // Billed, then refused: the attempt keeps what it cost. A duplicate
        // is retried, each attempt as refused as the first.
        let refused = response(
            &(events(&[
                json!({"choices":[{"index":0,"delta":{"tool_calls":[call(0, id, counter)]},
                    "finish_reason":"tool_calls"}]}),
                json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2,
                    "total_tokens":12}}),
            ]) + "data: [DONE]\n\n"),
        );
        let mut replies = vec![
            response(&chat(Some(json!([call(0, "old", counter)])))),
            response(&chat(None)),
        ];
        replies.push(refused);
        let (tmp, peer) = fixture(replies, json!({}));
        let dir = tmp.path();
        assert_eq!(run_in(dir).status.code(), Some(0));
        let next = crate::command::path(dir, "session/tool-1.bin");
        if collision {
            fs::write(&next, "do not overwrite").unwrap();
            fs::set_permissions(&next, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let result = run_in(dir);
        assert_eq!(result.status.code(), Some(1));
        let error = if collision {
            "PathAlreadyExists"
        } else {
            "DuplicateToolCall"
        };
        assert!(stderr(&result).contains(error));
        assert_eq!(read(dir, "counter"), b"x");
        if collision {
            assert_eq!(fs::read(next).unwrap(), b"do not overwrite");
        } else {
            let log = log(dir);
            let attempt = of_type(&log, "attempt").pop().unwrap();
            assert_eq!(attempt["error"], "DuplicateToolCall");
            assert_eq!(attempt["usage"]["prompt_tokens"], 10);
        }
        peer.finish();
    }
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
