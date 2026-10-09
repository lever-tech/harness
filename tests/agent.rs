mod support;
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, time::Duration};
use support::{
    Peer, assert_prefix_stable, body, call, chat, events, lh, records, response, responses, stream,
    write,
};

/// `lh run` of one prompt with JSON output.
fn turn<'a>(config: &'a str, session: &'a str, prompt: &'a str) -> [&'a str; 8] {
    [
        "run",
        "--config",
        config,
        "--session",
        session,
        "--prompt",
        prompt,
        "--json",
    ]
}
/// `lh run` of one prompt with `dir/config` and `dir/session`.
fn run(dir: &Path, prompt: &str) -> std::process::Output {
    support::output(lh(dir).args(turn("config", "session", prompt)))
}
/// Write `dir/config` from a flat single-profile configuration.
fn configure(dir: &Path, config: Value) {
    write(&dir.join("config"), support::config(config));
}
/// Write `dir/policy` with no rules.
fn policy(dir: &Path, fallback: &str) {
    write(
        &dir.join("policy"),
        json!({"version":1,"fallback":fallback,"fragments":[]}),
    );
}
#[test]
fn both_wires_execute_and_continue_with_recorded_output() {
    for wire in ["chat_completions", "openai_responses"] {
        let tmp = support::tempdir();
        let peer = Peer::start(vec![
            response(&stream(
                wire,
                Some(json!([call(
                    0,
                    "call-1",
                    "printf result-token; printf artifact > marker; printf x >> counter"
                )])),
            )),
            response(&stream(wire, None)),
            response(&stream(
                wire,
                Some(json!([call(
                    0,
                    "call-2",
                    "printf second-token; printf y >> counter"
                )])),
            )),
            response(&stream(wire, None)),
        ]);
        configure(
            tmp.path(),
            json!({"version":1,"endpoint":format!("{}/model",peer.url),"model":"fixture","wire":wire,"allow_http":true,"policy":"policy"}),
        );
        policy(tmp.path(), "allow");
        let output = run(tmp.path(), "fixture");
        support::succeeded(&output);
        assert_eq!(fs::read(tmp.path().join("marker")).unwrap(), b"artifact");
        assert_eq!(
            fs::read(tmp.path().join("session/tool-0.bin")).unwrap(),
            b"result-token"
        );
        assert_eq!(
            fs::metadata(tmp.path().join("session"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let original = fs::read(tmp.path().join("session/conversation.jsonl")).unwrap();
        let continued = run(tmp.path(), "second user turn");
        support::succeeded(&continued);
        assert!(String::from_utf8_lossy(&continued.stdout).contains("\"turn\":2"));
        assert!(
            fs::read(tmp.path().join("session/conversation.jsonl"))
                .unwrap()
                .starts_with(&original)
        );
        assert_eq!(
            fs::read(tmp.path().join("session/tool-0.bin")).unwrap(),
            b"result-token"
        );
        assert_eq!(
            fs::read(tmp.path().join("session/tool-1.bin")).unwrap(),
            b"second-token"
        );
        assert_eq!(fs::read(tmp.path().join("counter")).unwrap(), b"xy");
        let requests = peer.finish();
        assert_eq!(requests.len(), 4);
        assert!(String::from_utf8_lossy(&requests[1].body).contains("result-token"));
        assert_prefix_stable(wire, &requests);
        let body: Value = serde_json::from_slice(&requests[2].body).unwrap();
        // The system message is the user's instructions alone: nothing about
        // the session, its working directory, or the system is injected. On
        // Responses it is the `instructions`.
        let (system, input) = if wire == "chat_completions" {
            let messages = body["messages"].as_array().unwrap();
            (&messages[0]["content"], &messages[1..])
        } else {
            (
                &body["instructions"],
                &body["input"].as_array().unwrap()[..],
            )
        };
        let instructions = include_str!("../src/prompts/instructions.md");
        assert_eq!(system.as_str().unwrap(), instructions.trim_end());
        assert_eq!(input[0]["content"], "fixture");
        assert_eq!(input.last().unwrap()["content"], "second user turn");
        if wire == "openai_responses" {
            let original: Vec<Value> = original
                .split(|&b| b == b'\n')
                .filter(|l| !l.is_empty())
                .map(|l| serde_json::from_slice(l).unwrap())
                .collect();
            let outputs: Vec<_> = original
                .iter()
                .filter_map(|r| r["message"]["provider_state"]["output"].as_array())
                .flatten()
                .cloned()
                .collect();
            let replay: Vec<_> = input
                .iter()
                .filter(|v| v.get("id").is_some())
                .cloned()
                .collect();
            assert_eq!(replay, outputs);
            assert_eq!(replay[0]["encrypted_content"], "opaque-synthetic-reasoning");
        }
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(body["model"], "fixture");
        assert_eq!(prompts(&tmp.path().join("session")), 2);
        assert_eq!(fs::read(tmp.path().join("counter")).unwrap(), b"xy");
    }
}
/// Each request repeats the one before it and only adds to its end, across
/// process restarts too, so prefix caches keep hitting. Equal values encode to
/// equal bytes: object keys are sorted.
#[test]
fn a_view_call_sends_its_file_and_a_later_turn_needs_it_unchanged() {
    // A synthetic PNG: 1x1, with chunks the reader skips.
    let chunk = |kind: &[u8], data: &[u8]| {
        [&(data.len() as u32).to_be_bytes()[..], kind, data, &[0; 4]].concat()
    };
    let png = [
        &b"\x89PNG\r\n\x1a\n"[..],
        &chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]),
        &chunk(b"IDAT", b"x"),
        &chunk(b"IEND", b""),
    ]
    .concat();
    for wire in ["chat_completions", "openai_responses"] {
        let view = json!({"command":"cat shot.png; printf noise >&2","view":true}).to_string();
        let calls = json!([
            {"index":0,"id":"call-1","type":"function","function":{"name":"shell","arguments":view}},
            call(1, "call-2", "printf plain"),
        ]);
        let (tmp, peer) = fixture(
            vec![
                response(&stream(wire, Some(calls))),
                response(&stream(wire, None)),
                response(&stream(wire, None)),
                error_reply("413 Payload Too Large"),
            ],
            json!({"wire":wire,"media":["image/png"]}),
        );
        fs::write(tmp.path().join("shot.png"), &png).unwrap();
        support::succeeded(&run(tmp.path(), "look"));
        let session = tmp.path().join("session");
        let stored: Vec<_> = (fs::read_dir(&session).unwrap())
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().contains("/media-"))
            .collect();
        assert_eq!(stored.len(), 1);
        assert_eq!(fs::read(&stored[0]).unwrap(), png);
        support::succeeded(&run(tmp.path(), "again"));
        // A provider's refusal says how to remove the files.
        let output = run(tmp.path(), "too big");
        let fix = format!(
            "lh: the conversation holds files: open it with `lh --session {}` and remove them with Esc",
            session.display()
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains(&fix));
        let requests = peer.finish();
        assert_eq!(requests.len(), 4);
        assert_prefix_stable(wire, &requests);
        let body = body(&requests[1]);
        let url = "data:image/png;base64,iVBORw0KGgo";
        // Chat sends the file in a user message after the batch.
        let (input, viewed) = match wire {
            "chat_completions" => (&body["messages"], &body["messages"][5]),
            _ => (&body["input"], &body["input"][4]["output"]),
        };
        assert!(viewed.to_string().contains(url), "{input}");
        assert!(
            input
                .to_string()
                .contains("attached: image/png 1x1, 58 bytes\\n\\nnoise")
        );
        // So does a stored file changed, gone, or of a type the profile no
        // longer takes; each stops the request before it is sent.
        let fails = |name: &str| {
            let output = run(tmp.path(), "once more");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success());
            assert!(stderr.contains(name) && stderr.contains(&fix), "{stderr}");
        };
        fs::write(&stored[0], b"changed").unwrap();
        fails("MediaChanged");
        fs::remove_file(&stored[0]).unwrap();
        fails("MissingMedia");
        let config = fs::read_to_string(tmp.path().join("config")).unwrap();
        fs::write(
            tmp.path().join("config"),
            config.replace("image/png", "image/jpeg"),
        )
        .unwrap();
        fails("UnsupportedMedia");
    }
}
/// A view call that gives no file says why, and how stdout starts.
#[test]
fn a_view_call_without_a_file_says_why() {
    for wire in ["chat_completions", "openai_responses"] {
        let view = |command: &str| json!({"command":command,"view":true}).to_string();
        let calls = json!([
            {"index":0,"id":"call-1","type":"function","function":{"name":"shell","arguments":view("printf 'usage: x'")}},
            {"index":1,"id":"call-2","type":"function","function":{"name":"shell","arguments":view("exit 3")}},
        ]);
        let (tmp, peer) = fixture(
            vec![
                response(&stream(wire, Some(calls))),
                response(&stream(wire, None)),
            ],
            json!({"wire":wire,"media":["image/png"]}),
        );
        support::succeeded(&run(tmp.path(), "look"));
        let requests = peer.finish();
        let sent = body(&requests[1]).to_string();
        let refused = r#"no file attached: stdout is not PNG: convert it; it starts \"usage: x\""#;
        assert!(sent.contains(refused), "{sent}");
        assert!(
            sent.contains("exit 3\\nno file attached: the command failed"),
            "{sent}"
        );
        // The record keeps why a call that succeeded gave no file.
        let log = records(&tmp.path().join("session/conversation.jsonl"));
        let errors: Vec<_> = (log.iter())
            .filter_map(|r| r["message"]["result"].as_object())
            .map(|result| result.get("error").cloned())
            .collect();
        assert_eq!(errors, [Some(json!("stdout is not PNG: convert it")), None]);
    }
}
#[test]
fn ask_deny_and_unanswerable_calls_never_execute() {
    for wire in ["chat_completions", "openai_responses"] {
        for mode in ["ask", "deny", "duplicate", "partial"] {
            let tmp = support::tempdir();
            let mut calls = json!([
                call(0, "one", "printf unsafe > marker"),
                call(1, "two", "printf unsafe > marker")
            ]);
            if mode == "duplicate" {
                calls[1]["id"] = "one".into();
            }
            let mut body = stream(wire, Some(calls));
            if mode == "partial" {
                let at = body.rfind("data: ").unwrap();
                body.truncate(at);
            }
            let peer = Peer::start(if mode == "deny" {
                vec![response(&body), response(&stream(wire, None))]
            } else {
                vec![response(&body)]
            });
            configure(
                tmp.path(),
                json!({"version":1,"endpoint":peer.url,"model":"fixture","wire":wire,"allow_http":true,"policy":"policy","retry_max":0}),
            );
            write(
                &tmp.path().join("policy"),
                json!({"version":1,"fallback":if mode=="ask"||mode=="deny"{mode}else{"allow"},"fragments":[]}),
            );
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
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!tmp.path().join("marker").exists());
            peer.finish();
            let log = fs::read_to_string(tmp.path().join("session/conversation.jsonl")).unwrap();
            if mode == "ask" {
                assert!(log.contains(r#""reason":"approval_required""#));
            }
            if mode == "partial" {
                // Calls from a broken stream are never kept.
                assert!(!log.contains("tool_calls"));
            }
        }
    }
}
#[test]
fn calls_that_cannot_run_are_answered_and_the_turn_goes_on() {
    for wire in ["chat_completions", "openai_responses"] {
        let mut calls = vec![
            call(0, "runs", "printf ran > marker"),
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
        let slow = r#"echo 1000 > "$LH_CLOCK"; exec sleep 600"#;
        calls[4]["function"]["arguments"] =
            json!({"command":slow,"timeout_s":1}).to_string().into();
        calls.extend((5..16).map(|i| call(i, &format!("extra-{i}"), "true")));
        let replies = vec![
            response(&stream(wire, Some(Value::Array(calls)))),
            response(&stream(wire, None)),
            response(&stream(wire, None)),
        ];
        let (tmp, peer) = fixture(replies, json!({"wire":wire}));
        let output = run(tmp.path(), "fixture");
        assert!(
            output.status.success(),
            "{wire}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(tmp.path().join("marker")).unwrap(),
            "ran"
        );
        // The log loads again.
        let output = run_in(tmp.path());
        assert!(
            output.status.success(),
            "{wire}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let requests = peer.finish();
        assert_eq!(requests.len(), 3, "{wire}");
        let body = body(&requests[1]);
        let items = body[if wire == "chat_completions" {
            "messages"
        } else {
            "input"
        }]
        .as_array()
        .unwrap()
        .clone();
        // What each call's result says, and the arguments sent back.
        let result = |id: &str| {
            let item = items.iter().find(|i| {
                i["tool_call_id"] == id
                    || (i["type"] == "function_call_output" && i["call_id"] == id)
            });
            let item = item.unwrap_or_else(|| panic!("{wire}: no result for {id}"));
            let text = item.get("content").or(item.get("output")).unwrap();
            text.as_str().unwrap().lines().next().unwrap().to_owned()
        };
        let sent: Vec<_> = if wire == "chat_completions" {
            let reply = items.iter().find(|i| i["tool_calls"].is_array()).unwrap();
            let calls = reply["tool_calls"].as_array().unwrap();
            calls
                .iter()
                .map(|c| c["function"]["arguments"].clone())
                .collect()
        } else {
            let calls = items.iter().filter(|i| i["type"] == "function_call");
            calls.map(|c| c["arguments"].clone()).collect()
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
            r#"not run: unknown argument "dir"; the arguments are ["command", "description", "timeout_s"]"#
        );
        assert_eq!(result("slow"), "timed out", "{wire}");
        assert_eq!(result("extra-15"), "exit 0", "{wire}");
        let log = records(&tmp.path().join("session/conversation.jsonl"));
        let invalid = log
            .iter()
            .filter(|r| r["message"]["result"]["reason"] == "invalid");
        assert_eq!(invalid.count(), 3, "{wire}");
    }
}
#[test]
fn descriptions_off_drops_the_field_from_the_tool_schema() {
    let (tmp, peer) = fixture(
        vec![
            response(&stream(
                "chat_completions",
                Some(json!([call(0, "call-1", "printf literal-token")])),
            )),
            response(&stream("chat_completions", None)),
        ],
        json!({"command_descriptions": false}),
    );
    let output = run_in(tmp.path());
    support::succeeded(&output);
    assert_eq!(
        fs::read(tmp.path().join("session/tool-0.bin")).unwrap(),
        b"literal-token"
    );
    let requests = peer.finish();
    let request = body(&requests[0]);
    let tool = &request["tools"][0]["function"];
    assert_eq!(tool["parameters"]["required"], json!(["command"]));
    assert!(
        tool["parameters"]["properties"]
            .get("description")
            .is_none()
    );
    assert!(
        !tool["description"]
            .as_str()
            .unwrap()
            .contains("description")
    );
}

#[test]
fn invalid_configuration_and_cli_do_not_create_sessions() {
    let tmp = support::tempdir();
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":"http://127.0.0.1:1","model":"fixture","unknown":true}),
    );
    let result = run(tmp.path(), "x");
    assert_eq!(result.status.code(), Some(1));
    assert!(!tmp.path().join("session").exists());
    // A run that never started still ends with exactly one `done`.
    let stdout = String::from_utf8(result.stdout).unwrap();
    let done: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(
        [&done["type"], &done["outcome"], &done["error"]],
        [&json!("done"), &Value::Null, &json!("InvalidJson")]
    );
    // The facts that locate it: the parser's reason, the file, the line.
    let detail = done["detail"].as_str().unwrap();
    assert!(
        detail.starts_with("InvalidJson: unknown field `unknown`"),
        "{detail}"
    );
    assert!(
        detail.contains(" · path ~/config · line 1, column "),
        "{detail}"
    );
    assert!(done["at"].as_str().unwrap().starts_with("src/"), "{done}");
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(
        stderr.starts_with("lh: InvalidJson: unknown field `unknown`"),
        "{stderr}"
    );
    assert!(
        stderr.contains("\"unknown\":true") && stderr.contains("^"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("  at: "),
        "only LH_DEBUG shows where in lh: {stderr}"
    );
    assert_eq!(
        support::output(lh(tmp.path()).args(["--help", "--json"]))
            .status
            .code(),
        Some(2)
    );
    assert!(
        support::output(lh(tmp.path()).arg("--help"))
            .status
            .success()
    );
}
#[test]
fn a_missing_directory_names_the_field_and_file_that_named_it() {
    let tmp = support::tempdir();
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":"http://127.0.0.1:1","model":"fixture","allow_http":true,"cwd":"gone"}),
    );
    let result = support::output(
        lh(tmp.path())
            .env("LH_DEBUG", "1")
            .args(turn("config", "session", "x")),
    );
    assert_eq!(result.status.code(), Some(1));
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(stderr.starts_with("lh: InvalidDirectory: "), "{stderr}");
    assert!(stderr.contains("\n  path: ~/gone\n"), "{stderr}");
    assert!(
        stderr.contains("\n  in: field `cwd` of ~/config"),
        "{stderr}"
    );
    assert!(
        stderr.contains("\n  at: src/"),
        "LH_DEBUG shows where in lh: {stderr}"
    );
}
#[test]
fn policy_rust_dialect_and_safe_defaults() {
    let tmp = support::tempdir();
    write(
        &tmp.path().join("policy"),
        json!({"version":1,"fallback":"ask","fragments":[{"name":"pwd","rules":[{"pattern":"\\Apwd\\z","action":"allow"}]}]}),
    );
    for (text, exit) in [("pwd", 0), ("pwd\n", 4), ("echo pwd", 4)] {
        assert_eq!(
            support::output(
                lh(tmp.path())
                    .args(["policy", "check", "--policy", "policy"])
                    .args(["--command", text])
            )
            .status
            .code(),
            Some(exit)
        );
    }
}

#[test]
fn command_environment_excludes_selected_and_known_secrets() {
    let tmp = support::tempdir();
    let shell = "printf '%s|%s|%s|%s|%s' \"$FIXTURE_KEY\" \"$KEY_COPY\" \"$OPENAI_API_KEY\" \"$BASH_ENV\" \"$HTTPS_PROXY\"";
    let peer = Peer::start(vec![
        response(&chat(Some(json!([call(0, "one", shell)])))),
        response(&chat(None)),
    ]);
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture","allow_http":true,"api_key_command":"printenv FIXTURE_KEY","policy":"policy"}),
    );
    policy(tmp.path(), "allow");
    let result = support::output(
        lh(tmp.path())
            .env("FIXTURE_KEY", "synthetic-selected")
            .env("KEY_COPY", "synthetic-selected")
            .env("OPENAI_API_KEY", "synthetic-known")
            .env("BASH_ENV", "/nonexistent-fixture")
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .args(turn("config", "session", "fixture")),
    );
    assert_eq!(result.status.code(), Some(0));
    assert_eq!(
        fs::read(tmp.path().join("session/tool-0.bin")).unwrap(),
        b"||||"
    );
    let log = fs::read_to_string(tmp.path().join("session/conversation.jsonl")).unwrap();
    assert!(!log.contains("synthetic-selected") && !log.contains("synthetic-known"));
    assert!(peer.finish()[0].head.contains("Bearer synthetic-selected"));
}

#[test]
fn proxy_variables_count_only_with_proxy_env() {
    // Ignored by default: this proxy port is closed.
    let (tmp, peer) = fixture(vec![response(&chat(None))], json!({}));
    let direct = support::output(
        lh(tmp.path())
            .env("http_proxy", "http://127.0.0.1:9")
            .args(turn("config", "session", "fixture")),
    );
    assert_eq!(direct.status.code(), Some(0));
    assert!(peer.finish()[0].head.starts_with("POST / HTTP/1.1\r\n"));
    // With it, plain HTTP goes to the proxy, which is asked for the whole URL.
    // The origin is never looked up.
    let endpoint = "http://origin.invalid:8080/v1/chat";
    let (tmp, proxy) = fixture(
        vec![response(&chat(None))],
        json!({"endpoint":endpoint,"proxy_env":true}),
    );
    let proxied = support::output(
        lh(tmp.path())
            .env("http_proxy", &proxy.url)
            .env("no_proxy", "")
            .args(turn("config", "session", "fixture")),
    );
    assert_eq!(proxied.status.code(), Some(0));
    let head = &proxy.finish()[0].head;
    assert!(
        head.starts_with(&format!("POST {endpoint} HTTP/1.1\r\n")),
        "{head}"
    );
    assert!(head.contains("host: origin.invalid:8080\r\n"), "{head}");
}

#[test]
fn observed_cancellation_stops_batch_and_records_remaining_calls() {
    use std::{
        io::Read,
        process::Stdio,
        thread,
        time::{Duration, Instant},
    };
    let tmp = support::tempdir();
    let peer = Peer::start(vec![
        response(&chat(Some(json!([
            call(
                0,
                "one",
                "printf x >> counter; printf ready > ready; while :; do :; done"
            ),
            call(1, "two", "printf unsafe > marker")
        ])))),
        response(&chat(None)),
    ]);
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture","allow_http":true,"policy":"policy"}),
    );
    policy(tmp.path(), "allow");
    let mut child = lh(tmp.path())
        .args(turn("config", "session", "fixture"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).unwrap();
        bytes
    });
    let deadline = Instant::now() + support::HANG;
    while !tmp.path().join("ready").exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    let ready = tmp.path().join("ready").exists();
    let competing = run_in(tmp.path());
    assert_eq!(competing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&competing.stderr).contains("SessionBusy"));
    // SAFETY: child has not been reaped; signal only this exact owned fixture PID.
    let signaled = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(signaled, 0);
    // Startup and the competing-writer probe must not consume the cleanup budget.
    let deadline = Instant::now() + support::HANG;
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    if child.try_wait().unwrap().is_none() {
        let _ = child.kill();
    }
    let status = child.wait().unwrap();
    reader.join().unwrap();
    assert!(ready, "fixture command never started");
    assert_eq!(status.code(), Some(130));
    assert!(!tmp.path().join("marker").exists());
    let log = fs::read_to_string(tmp.path().join("session/conversation.jsonl")).unwrap();
    assert!(log.contains(r#""status":"cancelled""#));
    assert!(log.contains(r#""reason":"not_run""#));
    assert!(logged(tmp.path()).contains("Cancelled"));
    let continued = run_in(tmp.path());
    support::succeeded(&continued);
    assert_eq!(fs::read(tmp.path().join("counter")).unwrap(), b"x");
    assert!(!tmp.path().join("marker").exists());
    peer.finish();
}

#[test]
fn broken_required_output_is_not_success() {
    use std::{
        os::{fd::OwnedFd, unix::net::UnixStream},
        process::Stdio,
    };
    let (reader, writer) = UnixStream::pair().unwrap();
    drop(reader);
    let writer: OwnedFd = writer.into();
    let tmp = support::tempdir();
    let mut child = lh(tmp.path())
        .arg("--help")
        .stdout(Stdio::from(writer))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    assert!(!child.wait().unwrap().success());
}

#[test]
fn unread_stdout_pipe_does_not_prevent_cancellation() {
    use std::{
        io::Write,
        net::TcpListener,
        process::Stdio,
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (received, receipt) = mpsc::channel();
    let serving = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        support::read_request(&mut socket);
        received.send(()).unwrap();
        let chunk = json!({"choices":[{"index":0,"delta":{"content":"x".repeat(64*1024)},"finish_reason":null}]});
        let body = events(&vec![chunk; 8]) + &chat(None);
        let _ = socket.write_all(&response(&body));
    });
    let tmp = support::tempdir();
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":endpoint,"model":"fixture","allow_http":true,"policy":"policy"}),
    );
    policy(tmp.path(), "ask");
    let mut child = lh(tmp.path())
        .args(turn("config", "session", "fixture"))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    receipt.recv_timeout(support::HANG).unwrap();
    // Receipt-gated: work is active. Deliberately never drain the output pipe.
    thread::sleep(Duration::from_millis(100));
    // SAFETY: only this exact, unreaped fixture child is signaled.
    let signaled = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(signaled, 0);
    let deadline = Instant::now() + support::HANG;
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    if child.try_wait().unwrap().is_none() {
        let _ = child.kill();
    }
    let status = child.wait().unwrap();
    drop(child.stdout.take());
    serving.join().unwrap();
    assert_eq!(status.code(), Some(130));
    assert!(logged(tmp.path()).contains("Cancelled"));
}

fn run_in(path: &Path) -> std::process::Output {
    run(path, "next message")
}
/// The session's log, as text.
fn logged(path: &Path) -> String {
    fs::read_to_string(path.join("session/conversation.jsonl")).unwrap()
}
/// The prompts a session's log records.
fn prompts(session: &Path) -> usize {
    let log = records(&session.join("conversation.jsonl"));
    log.iter()
        .filter(|r| r["message"]["role"] == "user")
        .count()
}
fn write_records(path: &Path, records: &[Value]) {
    let text: String = records.iter().map(|r| format!("{r}\n")).collect();
    fs::write(path, text).unwrap();
}

#[test]
fn closed_stops_continue_with_fresh_policy_and_credentials_not_old_authority() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![
        response(&chat(Some(json!([call(0, "one", "printf x >> counter")])))),
        response(&chat(Some(json!([call(0, "two", "printf y >> counter")])))),
        response(&chat(Some(json!([call(
            0,
            "three",
            "printf z >> counter"
        )])))),
        response(&chat(Some(json!([call(0, "four", "printf w >> counter")])))),
        response(&chat(None)),
    ]);
    let mut config = support::config(
        json!({"version":1,"endpoint":peer.url,"model":"fixture","allow_http":true,
        "policy":"policy","api_key_command":"printenv FIRST_SYNTHETIC_KEY"}),
    );
    write(&tmp.path().join("config"), &config);
    write(
        &tmp.path().join("policy"),
        json!({"version":1,"fallback":"ask","fragments":[{"name":"one","rules":[{"pattern":"printf x","action":"allow"}]}]}),
    );
    let first = support::output(
        lh(tmp.path())
            .env("FIRST_SYNTHETIC_KEY", "synthetic-first")
            .args(turn("config", "session", "one")),
    );
    assert_eq!(first.status.code(), Some(4));
    config["policy"] = "fresh-policy".into();
    config["profiles"]["fixture"]["api_key_command"] = "printenv SECOND_SYNTHETIC_KEY".into();
    write(&tmp.path().join("config"), config);
    fs::remove_file(tmp.path().join("policy")).unwrap();
    for (policy, expected) in [("ask", 4), ("deny", 0)] {
        write(
            &tmp.path().join("fresh-policy"),
            json!({"version":1,"fallback":policy,"fragments":[]}),
        );
        let result = support::output(
            lh(tmp.path())
                .env("SECOND_SYNTHETIC_KEY", "synthetic-second")
                .args(turn("config", "session", "new message")),
        );
        assert_eq!(
            result.status.code(),
            Some(expected),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(fs::read(tmp.path().join("counter")).unwrap(), b"x");
    }
    let requests = peer.finish();
    // The first run makes two requests under the original key; every later
    // request uses the freshly configured key.
    assert!(requests[0].head.contains("Bearer synthetic-first"));
    assert!(requests[1].head.contains("Bearer synthetic-first"));
    for request in &requests[2..] {
        assert!(request.head.contains("Bearer synthetic-second"));
    }
    assert_eq!(prompts(&tmp.path().join("session")), 3);
    let log = fs::read_to_string(tmp.path().join("session/conversation.jsonl")).unwrap();
    assert!(!log.contains("synthetic-first") && !log.contains("synthetic-second"));
    assert_eq!(fs::read(tmp.path().join("counter")).unwrap(), b"x");
}

#[test]
fn incompatible_configuration_leaves_history_unchanged() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    fs::write(tmp.path().join("different-shell"), "#!/bin/sh\n").unwrap();
    fs::write(tmp.path().join("instructions"), "original instructions").unwrap();
    let config = support::config(
        json!({"version":1,"endpoint":peer.url,"model":"fixture","allow_http":true,
        "policy":"policy","instructions":"instructions","shell":"/bin/sh"}),
    );
    write(&tmp.path().join("config"), &config);
    policy(tmp.path(), "ask");
    assert!(run_in(tmp.path()).status.success());
    let log = tmp.path().join("session/conversation.jsonl");
    let original = fs::read(&log).unwrap();
    for (field, value, in_profile) in [
        ("model", json!("different-model"), true),
        ("endpoint", json!(format!("{}/different", peer.url)), true),
        ("wire", json!("openai_responses"), true),
        ("shell", json!("different-shell"), false),
    ] {
        let mut changed = config.clone();
        if in_profile {
            changed["profiles"]["fixture"][field] = value;
        } else {
            changed[field] = value;
        }
        write(&tmp.path().join("config"), changed);
        let result = run_in(tmp.path());
        assert_eq!(result.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("SessionConfigMismatch"),
            "{field}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(fs::read(&log).unwrap(), original);
    }
    write(&tmp.path().join("config"), config);
    fs::write(tmp.path().join("instructions"), "changed instructions").unwrap();
    assert!(String::from_utf8_lossy(&run_in(tmp.path()).stderr).contains("SessionConfigMismatch"));
    fs::write(tmp.path().join("instructions"), "original instructions").unwrap();
    assert!(run_in(tmp.path()).status.success());
    assert_eq!(peer.finish().len(), 2);
}

#[test]
fn a_changed_working_directory_continues_the_session() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    fs::create_dir(tmp.path().join("different-cwd")).unwrap();
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture",
        "allow_http":true,"policy":"policy"}),
    );
    policy(tmp.path(), "allow");
    assert!(run_in(tmp.path()).status.success());
    let log = tmp.path().join("session/conversation.jsonl");
    let before = records(&log).len();
    // The working directory is not part of a session's identity, so pointing
    // the config elsewhere continues the same log instead of failing.
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture",
        "allow_http":true,"policy":"policy","cwd":"different-cwd"}),
    );
    assert!(run_in(tmp.path()).status.success());
    assert!(records(&log).len() > before, "the turn continued the log");
    assert_eq!(prompts(&tmp.path().join("session")), 2);
    assert_eq!(peer.finish().len(), 2);
}

#[test]
fn damaged_history_is_never_repaired_or_executed() {
    for damage in ["interior", "wrong_result_id", "policy", "missing_artifact"] {
        let tmp = support::tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(json!([call(0, "old", "printf x >> counter")])))),
            response(&chat(Some(json!([call(0, "old", "printf x >> counter")])))),
        ]);
        configure(
            tmp.path(),
            json!({"version":1,"endpoint":peer.url,"model":"fixture",
            "allow_http":true,"policy":"policy"}),
        );
        policy(tmp.path(), "allow");
        assert_eq!(run_in(tmp.path()).status.code(), Some(1));
        peer.finish();
        let log = tmp.path().join("session/conversation.jsonl");
        let mut values = records(&log);
        match damage {
            "wrong_result_id" => {
                values
                    .iter_mut()
                    .find(|r| r["message"]["role"] == "tool")
                    .unwrap()["message"]["tool_call_id"] = "other".into();
            }
            "policy" => {
                values.iter_mut().find(|r| r["type"] == "policy").unwrap()["command"] =
                    "different".into();
            }
            "missing_artifact" => {
                fs::remove_file(tmp.path().join("session/tool-0.bin")).unwrap();
            }
            _ => {}
        }
        write_records(&log, &values);
        if damage == "interior" {
            let text = fs::read_to_string(&log)
                .unwrap()
                .replacen('\n', "\n{bad}\n", 1);
            fs::write(&log, text).unwrap();
        }
        let damaged = fs::read(&log).unwrap();
        let result = run_in(tmp.path());
        assert_eq!(result.status.code(), Some(1), "{damage}");
        if damage == "interior" {
            let stderr = String::from_utf8(result.stderr.clone()).unwrap();
            assert!(stderr.starts_with("lh: InvalidJson"), "{stderr}");
        }
        assert!(!String::from_utf8_lossy(&result.stderr).contains("Transport"));
        assert_eq!(fs::read(&log).unwrap(), damaged, "{damage}");
        assert_eq!(
            fs::read(tmp.path().join("counter")).unwrap(),
            b"x",
            "{damage}"
        );
        assert_eq!(fs::read(&log).unwrap(), damaged);
    }
}

#[test]
fn opaque_replay_must_agree_with_normalized_history_before_appending() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![response(&responses(None))]);
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture",
        "allow_http":true,"policy":"policy","wire":"openai_responses"}),
    );
    policy(tmp.path(), "ask");
    assert!(run_in(tmp.path()).status.success());
    peer.finish();
    let log = tmp.path().join("session/conversation.jsonl");
    let original = records(&log);
    for damage in ["text", "extra", "calls", "instructions"] {
        let mut damaged = original.clone();
        let message = &mut damaged
            .iter_mut()
            .find(|r| r["message"]["role"] == "assistant")
            .unwrap()["message"];
        match damage {
            "text" => message["content"] = "forged text".into(),
            "extra" => message["provider_state"]["wire"] = "chat_completions".into(),
            "calls" => {
                message["tool_calls"] = json!([{ "id":"injected", "type":"function", "function":{"name":"shell","arguments":"{\"command\":\"printf unsafe > counter\",\"cwd\":\".\"}"}}])
            }
            "instructions" => message["provider_state"]["output"][1]["role"] = "system".into(),
            _ => unreachable!(),
        }
        write_records(&log, &damaged);
        let before = fs::read(&log).unwrap();
        assert_eq!(run_in(tmp.path()).status.code(), Some(1), "{damage}");
        assert_eq!(fs::read(&log).unwrap(), before);
        assert!(!tmp.path().join("counter").exists());
    }
}

#[test]
fn duplicate_call_ids_and_artifact_collisions_never_repeat_or_overwrite() {
    for collision in [false, true] {
        let tmp = support::tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(json!([call(0, "old", "printf x >> counter")])))),
            response(&chat(None)),
            response(&chat(Some(json!([call(
                0,
                if collision { "new" } else { "old" },
                "printf x >> counter"
            )])))),
        ]);
        configure(
            tmp.path(),
            json!({"version":1,"endpoint":peer.url,"model":"fixture",
            "allow_http":true,"policy":"policy","retry_max":0}),
        );
        policy(tmp.path(), "allow");
        assert_eq!(run_in(tmp.path()).status.code(), Some(0));
        let next = tmp.path().join("session/tool-1.bin");
        if collision {
            fs::write(&next, "do not overwrite").unwrap();
            fs::set_permissions(&next, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let result = run_in(tmp.path());
        assert_eq!(result.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&result.stderr).contains(if collision {
                "PathAlreadyExists"
            } else {
                "DuplicateToolCall"
            })
        );
        assert_eq!(fs::read(tmp.path().join("counter")).unwrap(), b"x");
        if collision {
            assert_eq!(fs::read_to_string(next).unwrap(), "do not overwrite");
        }
        peer.finish();
    }
}

/// A peer, config, and allow-all policy in a fresh directory.
fn fixture(replies: Vec<Vec<u8>>, extra: Value) -> (support::TempDir, Peer) {
    let tmp = support::tempdir();
    let peer = Peer::start(replies);
    let mut config = json!({"version":1,"endpoint":peer.url,"model":"fixture",
        "allow_http":true,"policy":"policy"});
    config
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    configure(tmp.path(), config);
    policy(tmp.path(), "allow");
    (tmp, peer)
}
fn kinds(output: &std::process::Output, kind: &str) -> usize {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| serde_json::from_str::<Value>(line).unwrap()["type"] == kind)
        .count()
}

#[test]
fn broken_stream_continues_from_the_text_already_shown() {
    for wire in ["chat_completions", "openai_responses"] {
        let truncated = if wire == "chat_completions" {
            events(&[
                json!({"choices":[{"index":0,"delta":{"content":"shown-text"},"finish_reason":null}]}),
            ])
        } else {
            events(&[
                json!({"type":"response.created","response":{"id":"response-fixture"}}),
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"m","role":"assistant","status":"in_progress","content":[]}}),
                json!({"type":"response.output_text.delta","item_id":"m","output_index":0,"content_index":0,"delta":"shown-text"}),
            ])
        };
        let (tmp, peer) = fixture(
            vec![response(&truncated), response(&stream(wire, None))],
            json!({"wire":wire}),
        );
        let output = run_in(tmp.path());
        assert!(
            output.status.success(),
            "{wire}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(kinds(&output, "attempt"), 2, "{wire}");
        let requests = peer.finish();
        assert_eq!(requests.len(), 2, "{wire}");
        // The second attempt sends the shown text back as an assistant message.
        let body = body(&requests[1]);
        let input = body
            .get("messages")
            .or(body.get("input"))
            .unwrap()
            .as_array()
            .unwrap();
        let last = input.last().unwrap();
        assert_eq!(last["role"], "assistant", "{wire}");
        assert!(last.to_string().contains("shown-text"), "{wire}");
        // The log holds the kept text and the answer, each once.
        let log = records(&tmp.path().join("session/conversation.jsonl"));
        let assistant: Vec<_> = log
            .iter()
            .filter(|r| r["message"]["role"] == "assistant")
            .collect();
        assert_eq!(assistant.len(), 2, "{wire}");
        assert_eq!(assistant[0]["message"]["content"], "shown-text", "{wire}");
        assert!(assistant[0]["usage"].is_null());
    }
}

#[test]
fn reasoning_only_truncation_continues() {
    let truncated = events(&[
        json!({"choices":[{"index":0,"delta":{"reasoning":"half a thought"},"finish_reason":null}]}),
    ]);
    let (tmp, peer) = fixture(vec![response(&truncated), response(&chat(None))], json!({}));
    assert!(run_in(tmp.path()).status.success());
    let requests = peer.finish();
    let body = body(&requests[1]);
    let last = body["messages"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["role"], "assistant");
    assert_eq!(last["reasoning"], "half a thought");
}

/// The log alone answers the questions an analysis asks of a past session:
/// what answered, which turn each record belongs to, which request each reply
/// came from, what each command did, and how the turn ended.
#[test]
fn the_log_numbers_turns_and_carries_the_facts() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![
        response(&chat(Some(json!([call(0, "call-1", "printf one")])))),
        response(&chat(Some(json!([
            call(0, "call-2", "printf two"),
            call(1, "call-3", "printf three")
        ])))),
        response(&chat(None)),
    ]);
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture","allow_http":true,
            "policy":"policy","retry_max":0,"reasoning_effort":"high"}),
    );
    policy(tmp.path(), "allow");
    let args = turn("config", "session", "fixture");
    let output = support::output(lh(tmp.path()).args(args).args(["--effort", "low"]));
    support::succeeded(&output);
    peer.finish();
    let log = records(&tmp.path().join("session/conversation.jsonl"));
    // What answered: the header, then the turn's settings.
    assert_eq!(
        (log[0]["type"].as_str(), log[0]["model"].as_str()),
        (Some("session"), Some("fixture"))
    );
    assert_eq!(log[0]["wire"], "chat_completions");
    let started = &log[1];
    assert_eq!(
        (started["type"].as_str(), started["turn"].as_u64()),
        (Some("started"), Some(1))
    );
    assert_eq!(started["settings"]["profile"], "fixture");
    assert_eq!(started["settings"]["effort"], "low", "the explicit effort");
    assert!(started["at_ms"].is_u64());
    // Every reply follows the attempt that brought it.
    let kinds: Vec<&str> = (log[2..].iter())
        .map(
            |r| match (r["type"].as_str().unwrap(), &r["message"]["role"]) {
                ("message", role) => role.as_str().unwrap(),
                (kind, _) => kind,
            },
        )
        .collect();
    assert_eq!(
        kinds,
        [
            "user",
            "attempt",
            "assistant",
            "policy",
            "tool",
            "attempt",
            "assistant",
            "policy",
            "tool",
            "policy",
            "tool",
            "attempt",
            "assistant",
            "done"
        ]
    );
    for attempt in log.iter().filter(|r| r["type"] == "attempt") {
        assert_eq!(
            (attempt["attempt"].as_u64(), attempt["http_status"].as_u64()),
            (Some(1), Some(200))
        );
        assert!(
            attempt["error"].is_null() && attempt["ms"].is_u64(),
            "{attempt}"
        );
        assert_eq!(attempt["body_sha256"].as_str().unwrap().len(), 16);
    }
    // What each command did.
    let tools = log.iter().filter(|r| r["message"]["role"] == "tool");
    for (index, tool) in tools.enumerate() {
        let result = &tool["message"]["result"];
        assert_eq!(
            (result["status"].as_str(), result["exit_code"].as_u64()),
            (Some("exited"), Some(0))
        );
        assert_eq!(result["artifact"], format!("tool-{index}.bin"));
        assert!(
            result["elapsed_ms"].is_u64() && result["error"].is_null(),
            "{result}"
        );
    }
    // How the turn ended, and when.
    let done = log.last().unwrap();
    assert_eq!(done["outcome"], "completed");
    assert!(done["error"].is_null() && done["ms"].is_u64(), "{done}");
    // `--json` printed the same records, in the same order.
    let printed: Vec<Value> = (String::from_utf8_lossy(&output.stdout).lines())
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|event: &Value| {
            !["text", "reasoning", "warning"].contains(&event["type"].as_str().unwrap())
        })
        .collect();
    assert_eq!(printed, log[1..]);
}

#[test]
fn a_context_window_without_a_compaction_threshold_warns_on_stderr() {
    let wire = "chat_completions";
    let (tmp, peer) = fixture(vec![answer(wire, "ok")], json!({"context_tokens":10000}));
    let output = run(tmp.path(), "one");
    support::succeeded(&output);
    assert_eq!(peer.finish().len(), 1);
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("lh: warning: ContextWindowWithoutCompaction"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Setting the threshold too makes the configuration silent.
    let (tmp, peer) = fixture(
        vec![answer(wire, "ok")],
        json!({"context_tokens":10000,"compact_threshold":9000}),
    );
    let output = run(tmp.path(), "one");
    support::succeeded(&output);
    assert_eq!(peer.finish().len(), 1);
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("warning"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_failing_provider_gets_exactly_five_attempts() {
    let (tmp, peer) = fixture(vec![error_reply("503 Service Unavailable"); 5], json!({}));
    let output = run_in(tmp.path());
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(kinds(&output, "attempt"), 5);
    assert_eq!(peer.finish().len(), 5);
    let debug = logged(tmp.path());
    assert_eq!(debug.matches("\"type\":\"attempt\"").count(), 5);
    assert!(debug.contains("\"http_status\":503"));
}

#[test]
fn a_401_runs_the_key_command_once_more() {
    let unauthorized = || error_reply("401 Unauthorized");
    let replies = vec![
        unauthorized(),
        response(&chat(None)),
        unauthorized(),
        unauthorized(),
    ];
    let state = support::tempdir();
    let used = state.path().join("used");
    let command = format!(
        "if [ -e '{0}' ]; then echo synthetic-second; else touch '{0}'; echo synthetic-first; fi",
        used.display()
    );
    let (tmp, peer) = fixture(replies, json!({"api_key_command": command}));
    // A short-lived token: the first key has expired; the new one works.
    assert_eq!(run_in(tmp.path()).status.code(), Some(0));
    // A key the provider still refuses is final after one renewal.
    assert_eq!(run_in(tmp.path()).status.code(), Some(1));
    let heads: Vec<_> = peer.finish().into_iter().map(|r| r.head).collect();
    let keys = ["first", "second", "second", "second"];
    assert_eq!(heads.len(), keys.len());
    for (head, key) in heads.iter().zip(keys) {
        assert!(head.contains(&format!("Bearer synthetic-{key}")), "{head}");
    }
}

#[test]
fn a_failed_request_shows_the_providers_message_but_never_records_it() {
    let body = r#"{"error":{"type":"server_error","message":"Upstream request failed: this model trains on\nrequest data."}}"#;
    let reply = format!(
        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes();
    let (tmp, peer) = fixture(vec![reply], json!({}));
    let output = run_in(tmp.path());
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(peer.finish().len(), 1);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(
            r#""content":"provider 400: Upstream request failed: this model trains on request data.""#
        ),
        "{stdout}"
    );
    let log = logged(tmp.path());
    assert!(
        log.contains(r#""type":"attempt""#) && log.contains(r#""http_status":400"#),
        "{log}"
    );
    assert!(!log.contains("trains on"), "a body never reaches the log");
}

#[test]
fn a_streamed_error_shows_the_providers_message_but_never_records_it() {
    for wire in ["chat_completions", "openai_responses"] {
        let failed = if wire == "chat_completions" {
            events(&[json!({"error":{"message":"quota\nspent"}})])
        } else {
            events(&[
                json!({"type":"response.created","response":{"id":"r"}}),
                json!({"type":"response.failed","response":{"id":"r","error":{"message":"quota\nspent"}}}),
            ])
        };
        let (tmp, peer) = fixture(vec![response(&failed); 5], json!({"wire":wire}));
        let output = run_in(tmp.path());
        assert_eq!(output.status.code(), Some(1), "{wire}");
        assert_eq!(peer.finish().len(), 5, "{wire}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(r#""content":"provider: quota spent""#),
            "{wire}: {stdout}"
        );
        assert!(
            stdout.contains(r#""error":"ProviderError""#),
            "{wire}: {stdout}"
        );
        assert!(!logged(tmp.path()).contains("quota"), "{wire}");
    }
}

#[test]
fn a_failed_request_without_a_message_reports_only_the_status() {
    let (tmp, peer) = fixture(vec![error_reply("400 Bad Request")], json!({}));
    let output = run_in(tmp.path());
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(peer.finish().len(), 1);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains(r#""provider "#), "{stdout}");
    assert!(stdout.contains(r#""error":"HttpStatus""#), "{stdout}");
}

/// A peer that answers every request with `reply` until the returned stop
/// is called, which gives how many requests it served. The run under test has
/// ended by then, so the count does not depend on how fast it started.
fn repeating_peer(reply: Vec<u8>) -> (String, impl FnOnce() -> usize) {
    use std::{
        io::Write,
        net::TcpListener,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread,
    };
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        let mut count = 0;
        while !stopped.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    support::read_request(&mut stream);
                    let _ = stream.write_all(&reply);
                    count += 1;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("{e}"),
            }
        }
        count
    });
    let finish = move || {
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap()
    };
    (url, finish)
}

#[test]
fn a_capped_or_filtered_reply_is_final_on_both_wires() {
    for wire in ["chat_completions", "openai_responses"] {
        let tmp = support::tempdir();
        let capped = if wire == "chat_completions" {
            response(
                &(events(&[
                    json!({"choices":[{"index":0,"delta":{"content":"cut off"},"finish_reason":"length"}]}),
                ]) + "data: [DONE]\n\n"),
            )
        } else {
            response(&events(&[
                json!({"type":"response.created","response":{"id":"response-fixture"}}),
                json!({"type":"response.incomplete","response":{"id":"response-fixture"}}),
            ]))
        };
        let (url, served) = repeating_peer(capped);
        configure(
            tmp.path(),
            json!({"version":1,"endpoint":url,"model":"fixture","wire":wire,
                "allow_http":true,"policy":"policy","retry_max":4,"retry_base_ms":1}),
        );
        policy(tmp.path(), "allow");
        let output = run_in(tmp.path());
        assert_eq!(output.status.code(), Some(1), "{wire}");
        // A semantic stop repeats the same request, so it is never retried.
        assert_eq!(served(), 1, "{wire}");
        let log = fs::read_to_string(tmp.path().join("session/conversation.jsonl")).unwrap();
        assert!(!log.contains("cut off"), "{wire}");
    }
}

#[test]
fn a_refusal_is_final_on_both_wires() {
    for wire in ["chat_completions", "openai_responses"] {
        let tmp = support::tempdir();
        let refused = if wire == "chat_completions" {
            response(
                &(events(&[json!({"choices":[{"index":0,"delta":{"refusal":"I cannot help"}}]})])
                    + "data: [DONE]\n\n"),
            )
        } else {
            let message = json!({"id":"m","type":"message","role":"assistant","status":"completed",
                "content":[{"type":"refusal","refusal":"I cannot help"}]});
            response(&events(&[
                json!({"type":"response.created","response":{"id":"response-fixture"}}),
                json!({"type":"response.output_item.added","output_index":0,"item":message.clone()}),
                json!({"type":"response.output_item.done","output_index":0,"item":message}),
                json!({"type":"response.completed","response":{"id":"response-fixture"}}),
            ]))
        };
        let (url, served) = repeating_peer(refused);
        configure(
            tmp.path(),
            json!({"version":1,"endpoint":url,"model":"fixture","wire":wire,
                "allow_http":true,"policy":"policy","retry_max":4,"retry_base_ms":1}),
        );
        policy(tmp.path(), "allow");
        let output = run_in(tmp.path());
        assert_eq!(output.status.code(), Some(1), "{wire}");
        assert_eq!(served(), 1, "{wire}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("ProviderRefusal"),
            "{wire}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn a_completed_reply_with_nothing_to_send_is_retried() {
    let empty = events(&[
        json!({"type":"response.created","response":{"id":"response-fixture"}}),
        json!({"type":"response.completed","response":{"id":"response-fixture","output":[]}}),
    ]);
    let (tmp, peer) = fixture(
        vec![
            response(&empty),
            response(&stream("openai_responses", None)),
        ],
        json!({"wire":"openai_responses","retry_max":2,"retry_base_ms":1}),
    );
    let output = run_in(tmp.path());
    support::succeeded(&output);
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body, requests[1].body);
}

#[test]
fn a_reply_whose_calls_cannot_be_answered_is_retried() {
    for (wire, many) in [
        ("chat_completions", false),
        ("openai_responses", false),
        ("chat_completions", true),
        ("openai_responses", true),
    ] {
        let tmp = support::tempdir();
        let bad_id = if wire == "chat_completions" {
            response(&chat(Some(json!([call(0, "", "pwd")]))))
        } else {
            let item = json!({"id":"i","type":"function_call","call_id":"","name":"shell",
                "arguments":"{}","status":"completed"});
            response(
                &(events(&[
                    json!({"type":"response.created","response":{"id":"response-fixture"}}),
                    json!({"type":"response.output_item.added","output_index":0,"item":item.clone()}),
                    json!({"type":"response.output_item.done","output_index":0,"item":item}),
                    json!({"type":"response.completed","response":{"id":"response-fixture"}}),
                ])),
            )
        };
        // More calls than one reply may hold.
        let calls = (0..17).map(|i| call(i, &format!("c{i}"), "true")).collect();
        let bad = match many {
            true => response(&stream(wire, Some(Value::Array(calls)))),
            false => bad_id,
        };
        let peer = Peer::start(vec![bad, response(&stream(wire, None))]);
        configure(
            tmp.path(),
            json!({"version":1,"endpoint":peer.url,"model":"fixture","wire":wire,
                "allow_http":true,"policy":"policy","retry_max":2,"retry_base_ms":1}),
        );
        policy(tmp.path(), "allow");
        let output = run_in(tmp.path());
        assert_eq!(
            output.status.code(),
            Some(0),
            "{wire}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let requests = peer.finish();
        assert_eq!(requests.len(), 2, "{wire}");
        assert_eq!(requests[0].body, requests[1].body, "{wire}");
    }
}

#[test]
fn malformed_stream_is_final_and_keeps_nothing() {
    let bad =
        events(&[json!({"choices":[{"index":0,"delta":{"content":"seen"},"finish_reason":null}]})])
            + "data: {bad json}\n\n";
    let (tmp, peer) = fixture(vec![response(&bad)], json!({}));
    let output = run_in(tmp.path());
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(peer.finish().len(), 1);
    let log = fs::read_to_string(tmp.path().join("session/conversation.jsonl")).unwrap();
    assert!(!log.contains("seen"));
    assert!(!log.contains("\"role\":\"assistant\""));
}

#[test]
fn slow_steady_stream_is_not_an_idle_timeout_but_a_stall_is() {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        process::Stdio,
    };
    for stall in [false, true] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let tmp = support::tempdir();
        configure(
            tmp.path(),
            json!({"version":1,"endpoint":endpoint,"model":"fixture",
                "allow_http":true,"policy":"policy","idle_timeout_ms":300,"retry_max":0}),
        );
        policy(tmp.path(), "allow");
        let mut child = lh(tmp.path())
            .args(turn("config", "session", "next message"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut socket = support::accept(&listener);
        support::read_request(&mut socket);
        let piece = events(&[
            json!({"choices":[{"index":0,"delta":{"content":"."},"finish_reason":null}]}),
        ]);
        let pieces = 8;
        let body = piece.repeat(pieces) + &chat(None);
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(head.as_bytes()).unwrap();
        if stall {
            socket.write_all(piece.as_bytes()).unwrap();
            support::until_closed(&mut socket, || {
                support::advance(tmp.path(), Duration::from_millis(400));
            });
        } else {
            // Each gap is under the idle limit; all of them are far over it.
            for _ in 0..pieces {
                support::advance(tmp.path(), Duration::from_millis(200));
                socket.write_all(piece.as_bytes()).unwrap();
                // The next gap starts once this piece is through.
                let text = |line: &str| line.contains(r#""type":"text""#);
                assert!(lines.by_ref().any(|line| text(&line.unwrap())));
            }
            socket.write_all(chat(None).as_bytes()).unwrap();
        }
        lines.for_each(drop);
        let status = child.wait().unwrap();
        let mut stderr = String::new();
        child.stderr.unwrap().read_to_string(&mut stderr).unwrap();
        assert_eq!(status.success(), !stall, "{stderr}");
        assert_eq!(stderr.contains("RequestTimeout"), stall, "{stderr}");
    }
}

#[test]
fn cancelled_text_is_kept_and_sent_with_the_next_prompt() {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        process::Stdio,
        sync::mpsc,
        thread,
        time::Duration,
    };
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (sender, next) = mpsc::channel();
    let serving = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        support::read_request(&mut socket);
        let piece = events(&[
            json!({"choices":[{"index":0,"delta":{"content":"kept-text"},"finish_reason":null}]}),
        ]);
        let head =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 100000\r\n\r\n";
        let _ = socket.write_all(format!("{head}{piece}").as_bytes());
        // Stall until the client gives up.
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let _ = std::io::Read::read(&mut socket, &mut [0; 1]);
        let (mut socket, _) = listener.accept().unwrap();
        sender.send(support::read_request(&mut socket)).unwrap();
        let _ = socket.write_all(&response(&chat(None)));
    });
    let tmp = support::tempdir();
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":endpoint,"model":"fixture",
            "allow_http":true,"policy":"policy"}),
    );
    policy(tmp.path(), "allow");
    let mut child = lh(tmp.path())
        .args(turn("config", "session", "first"))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    // Cancel only after the text has reached the reader.
    for line in lines.by_ref() {
        if line.unwrap().contains("\"type\":\"text\"") {
            break;
        }
    }
    // SAFETY: only this exact, unreaped fixture child is signaled.
    let sent = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(sent, 0);
    lines.for_each(drop);
    assert_eq!(child.wait().unwrap().code(), Some(130));
    let output = run_in(tmp.path());
    support::succeeded(&output);
    let request = next.recv_timeout(support::HANG).unwrap();
    serving.join().unwrap();
    let body = body(&request);
    let roles: Vec<_> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(roles, ["system", "user", "assistant", "user"]);
    assert_eq!(body["messages"][2]["content"], "kept-text");
}

#[test]
fn interrupted_calls_are_closed_and_the_session_continues() {
    let (tmp, peer) = fixture(
        vec![
            response(&chat(Some(json!([
                call(0, "one", "printf x >> counter"),
                call(1, "two", "printf y >> counter")
            ])))),
            response(&chat(None)),
            response(&chat(None)),
        ],
        json!({}),
    );
    assert!(run_in(tmp.path()).status.success());
    // Keep the log as if the process died after the first call ran.
    let log = tmp.path().join("session/conversation.jsonl");
    let mut values = records(&log);
    let first = values
        .iter()
        .position(|r| r["message"]["role"] == "tool")
        .unwrap();
    values.truncate(first);
    write_records(&log, &values);
    // And as if it died while writing the next record.
    let mut damaged = fs::read(&log).unwrap();
    damaged.extend(b"{\"type\":\"pol");
    fs::write(&log, &damaged).unwrap();
    // The next run drops the cut line, keeping the log as it was.
    let output = run_in(tmp.path());
    support::succeeded(&output);
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(
        shown.contains("the log ended in a line cut short"),
        "{shown}"
    );
    assert_eq!(
        fs::read(tmp.path().join("session/damaged-1.jsonl")).unwrap(),
        damaged
    );
    let kept = fs::read(&log).unwrap();
    assert!(kept.starts_with(&damaged[..damaged.len() - 11]));
    assert!(!String::from_utf8_lossy(&kept).contains("{\"type\":\"pol\n"));
    let requests = peer.finish();
    let body = body(&requests[2]);
    let messages = body["messages"].as_array().unwrap();
    let interrupted =
        "interrupted: the harness stopped while this call was pending; it may have run";
    assert_eq!(
        messages[3]["content"],
        format!("{interrupted}\noutput so far in tool-0.bin")
    );
    assert_eq!(messages[4]["content"], interrupted);
    // The result's record stays local.
    assert!(messages[3].get("result").is_none());
    // Nothing ran again.
    assert_eq!(fs::read(tmp.path().join("counter")).unwrap(), b"xy");
}

#[test]
fn json_streams_reasoning_records_it_and_replays_it_from_the_session() {
    let tmp = support::tempdir();
    let stream = events(&[
        json!({"choices":[{"index":0,"delta":{"reasoning":"weighing options"},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{"content":"finished"},"finish_reason":"stop"}]}),
    ]) + "data: [DONE]\n\n";
    let peer = Peer::start(vec![response(&stream), response(&chat(None))]);
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture",
        "allow_http":true,"policy":"policy"}),
    );
    policy(tmp.path(), "allow");
    let output = run_in(tmp.path());
    support::succeeded(&output);
    let events: Vec<Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        events.iter().any(|event| {
            event["type"] == "reasoning" && event["content"] == "weighing options"
        })
    );
    // `--json` prints the record as the log keeps it.
    let assistant = (events.iter())
        .find(|event| event["message"]["role"] == "assistant")
        .unwrap();
    assert_eq!(assistant["message"]["content"], "finished");
    assert_eq!(assistant["message"]["reasoning"], "weighing options");
    let log = records(&tmp.path().join("session/conversation.jsonl"));
    assert!(log.contains(assistant));
    // The next request replays the recorded trace verbatim.
    assert!(run_in(tmp.path()).status.success());
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    let body: Value = serde_json::from_slice(&requests[1].body).unwrap();
    let assistant = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "assistant")
        .unwrap();
    assert_eq!(assistant["reasoning"], "weighing options");
}

#[test]
fn headless_effort_flag_overrides_the_profile_default() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture",
        "allow_http":true,"policy":"policy","reasoning_effort":"medium"}),
    );
    policy(tmp.path(), "allow");
    let run = |session: &str, effort: Option<&str>| {
        let mut command = lh(tmp.path());
        command.args([
            "run",
            "--config",
            "config",
            "--session",
            session,
            "--prompt",
            "next message",
        ]);
        if let Some(effort) = effort {
            command.args(["--effort", effort]);
        }
        support::output(&mut command)
    };
    assert!(run("session", None).status.success());
    assert!(run("flagged", Some("default")).status.success());
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    let default = String::from_utf8_lossy(&requests[0].body);
    assert!(
        default.contains(r#""reasoning_effort":"medium""#),
        "{default}"
    );
    let flagged = String::from_utf8_lossy(&requests[1].body);
    assert!(!flagged.contains("reasoning_effort"), "{flagged}");
}

fn error_reply(status: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

#[test]
fn retryable_failures_repeat_the_same_request_with_growing_backoff() {
    let tmp = support::tempdir();
    let peer = Peer::start(vec![
        error_reply("503 Service Unavailable"),
        error_reply("429 Too Many Requests"),
        response(&chat(None)),
    ]);
    configure(
        tmp.path(),
        json!({
            "version":1,"endpoint":peer.url,"model":"fixture","allow_http":true,
            "policy":"policy","retry_max":3,"retry_base_ms":1,"retry_max_ms":4
        }),
    );
    policy(tmp.path(), "allow");
    let output = run(tmp.path(), "fixture");
    support::succeeded(&output);
    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    // Every attempt is byte-for-byte the same prepared request, and the
    // attempt event says so with one shared `body_sha256`; the hash never
    // carries the request text.
    assert_eq!(requests[0].body, requests[1].body);
    assert_eq!(requests[1].body, requests[2].body);
    let hashes: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["type"] == "attempt")
        .map(|event| event["body_sha256"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(hashes.len(), 3);
    assert_eq!(hashes[0], hashes[1], "a repeat of one body shares its hash");
    assert_eq!(hashes[1], hashes[2]);
    let hash = &hashes[0];
    assert_eq!(hash.len(), 16, "eight bytes as hex: {hash}");
    assert!(hash.chars().all(|c| c.is_ascii_hexdigit()), "{hash}");
}

#[test]
fn truncated_streams_without_output_are_retried() {
    for wire in ["chat_completions", "openai_responses"] {
        let tmp = support::tempdir();
        let truncated = if wire == "chat_completions" {
            events(&[json!({
                "choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]
            })])
        } else {
            events(&[json!({"type":"response.created","response":{"id":"response-fixture"}})])
        };
        let peer = Peer::start(vec![response(&truncated), response(&stream(wire, None))]);
        configure(
            tmp.path(),
            json!({
                "version":1,"endpoint":peer.url,"model":"fixture","wire":wire,"allow_http":true,
                "policy":"policy","retry_max":2,"retry_base_ms":1
            }),
        );
        policy(tmp.path(), "allow");
        let output = run(tmp.path(), "fixture");
        assert_eq!(
            output.status.code(),
            Some(0),
            "{wire}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let requests = peer.finish();
        assert_eq!(requests.len(), 2, "{wire}");
        assert_eq!(requests[0].body, requests[1].body, "{wire}");
    }
}

#[test]
fn non_retryable_status_is_not_repeated() {
    // A 400 is a caller/provider decision, not a transient fault.
    let tmp = support::tempdir();
    let peer = Peer::start(vec![error_reply("400 Bad Request")]);
    configure(
        tmp.path(),
        json!({
            "version":1,"endpoint":peer.url,"model":"fixture","allow_http":true,
            "policy":"policy","retry_max":4,"retry_base_ms":1
        }),
    );
    policy(tmp.path(), "allow");
    assert_eq!(run(tmp.path(), "fixture").status.code(), Some(1));
    assert_eq!(peer.finish().len(), 1);
}

#[test]
fn model_requests_are_not_capped_by_a_step_budget() {
    let tmp = support::tempdir();
    // Far more requests than the removed 16/128 model-request bound: the turn
    // keeps going until the model stops calling tools.
    let mut replies: Vec<Vec<u8>> = (0..20)
        .map(|i| {
            response(&chat(Some(json!([call(
                0,
                &format!("call-{i}"),
                "printf x >> counter"
            )]))))
        })
        .collect();
    replies.push(response(&chat(None)));
    let peer = Peer::start(replies);
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture",
        "allow_http":true,"policy":"policy"}),
    );
    policy(tmp.path(), "allow");
    let output = run(tmp.path(), "fixture");
    support::succeeded(&output);
    assert_eq!(fs::read(tmp.path().join("counter")).unwrap().len(), 20);
    assert_eq!(peer.finish().len(), 21);
}

/// A final answer `text` that reports 100 prompt tokens.
fn answer(wire: &str, text: &str) -> Vec<u8> {
    let stream = stream(wire, None).replace("\"finished\"", &json!(text).to_string());
    reported(wire, &stream, 100)
}
/// `stream` reporting `prompt` prompt tokens and 5 completion tokens.
fn reported(wire: &str, stream: &str, prompt: u64) -> Vec<u8> {
    let chat = wire == "chat_completions";
    let mut values: Vec<Value> = (stream.lines())
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    let last = values.last_mut().unwrap();
    if chat {
        last["usage"] = json!({"prompt_tokens":prompt,"completion_tokens":5});
    } else {
        last["response"]["usage"] = json!({"input_tokens":prompt,"output_tokens":5});
    }
    let done = if chat { "data: [DONE]\n\n" } else { "" };
    response(&(events(&values) + done))
}
/// The roles and texts a request sends: on Responses, the system message is
/// the `instructions`.
fn sent(wire: &str, captured: &support::Captured) -> Vec<(String, String)> {
    let body = body(captured);
    let (key, mut sent) = match wire {
        "chat_completions" => ("messages", Vec::new()),
        _ => {
            let instructions = body["instructions"].as_str().unwrap().to_owned();
            ("input", vec![("system".to_owned(), instructions)])
        }
    };
    sent.extend(
        (body[key].as_array().unwrap().iter())
            .filter(|item| item["role"].is_string())
            .map(|item| {
                let content = &item["content"];
                let text = match content.as_array() {
                    Some(parts) => parts
                        .iter()
                        .map(|p| p["text"].as_str().unwrap_or(""))
                        .collect(),
                    None => content.as_str().unwrap_or("").to_owned(),
                };
                (item["role"].as_str().unwrap().to_owned(), text)
            }),
    );
    sent
}

#[test]
fn a_threshold_compaction_extends_the_cached_request_and_keeps_only_the_summary() {
    for wire in ["chat_completions", "openai_responses"] {
        let calls = json!([call(0, "call-1", "echo tool-output")]);
        let replies = vec![
            reported(wire, &stream(wire, Some(calls)), 100),
            answer(wire, "the summary"),
            answer(wire, "after the compaction"),
            answer(wire, "second answer"),
        ];
        let extra = json!({"wire":wire,"compact":"compact.md","resume":"resume.md",
            "compact_threshold":100});
        let (tmp, peer) = fixture(replies, extra);
        fs::write(tmp.path().join("compact.md"), "Summarize.").unwrap();
        fs::write(tmp.path().join("resume.md"), "Go on.").unwrap();
        // Text mode: the summary is not the answer.
        let output = support::output(lh(tmp.path()).args(&turn("config", "session", "first")[..7]));
        support::succeeded(&output);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "after the compaction\n",
            "{wire}"
        );
        support::succeeded(&run(tmp.path(), "second"));
        let requests = peer.finish();
        assert_eq!(requests.len(), 4, "{wire}");
        // Each request repeats the one before it, until the edit deletes.
        assert_prefix_stable(wire, &requests[..2]);
        assert_prefix_stable(wire, &requests[2..]);
        // The compaction request is the one before, its results, and the prompt.
        let last = sent(wire, &requests[1]).pop().unwrap();
        assert_eq!(last, ("user".into(), "Summarize.".into()), "{wire}");
        // The turn goes on after the resume prompt, and the second turn
        // carries none of what the edit deleted.
        let mut expected = sent(wire, &requests[0])[..1].to_vec();
        for (role, text) in [
            ("user", "Summarize."),
            ("assistant", "the summary"),
            ("user", "Go on."),
        ] {
            expected.push((role.into(), text.into()));
        }
        assert_eq!(sent(wire, &requests[2]), expected, "{wire}");
        expected.extend([
            ("assistant".into(), "after the compaction".into()),
            ("user".into(), "second".into()),
        ]);
        assert_eq!(sent(wire, &requests[3]), expected, "{wire}");
        let records = records(&tmp.path().join("session/conversation.jsonl"));
        let edit = records.iter().find(|r| r["type"] == "edit").unwrap();
        assert_eq!(edit["messages"], json!([0, 4, 5]), "{wire}");
        assert!(records.iter().any(|r| r["message"]["prompt"] == "compact"));
    }
}

#[test]
fn a_failed_compaction_changes_nothing_and_the_turn_goes_on() {
    let wire = "chat_completions";
    let calls = json!([call(0, "call-1", "echo tool-output")]);
    let replies = vec![
        reported(wire, &stream(wire, Some(calls)), 100),
        error_reply("400 Bad Request"),
        answer(wire, "after the failure"),
    ];
    let (tmp, peer) = fixture(replies, json!({"compact_threshold":100}));
    // The turn compacts after the batch, fails, and still succeeds.
    let output = run(tmp.path(), "first");
    support::succeeded(&output);
    assert_eq!(kinds(&output, "compacting"), 1);
    let compacted = String::from_utf8_lossy(&output.stdout);
    assert!(
        compacted.contains(r#""type":"compacted","removed":0,"error":"HttpStatus""#),
        "{compacted}"
    );
    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    // Unset `compact` sends the built-in prompt; the failure left the
    // conversation as it was.
    let prompt = sent(wire, &requests[1]).pop().unwrap().1;
    assert_eq!(prompt, include_str!("../src/prompts/compact.md"));
    let after = String::from_utf8_lossy(&requests[2].body).into_owned();
    assert!(after.contains("tool-output"), "{after}");
    assert!(!after.contains("The context is nearly full"), "{after}");
}

#[test]
fn a_scripted_run_names_its_session_like_the_ui_does() {
    let wire = "chat_completions";
    let (tmp, peer) = fixture(vec![answer(wire, "done")], json!({}));
    let named = support::output(lh(tmp.path()).args([
        "run",
        "--config",
        "config",
        "--session",
        "session",
        "--prompt",
        "p",
        "--json",
        "--name",
        "parser",
    ]));
    support::succeeded(&named);
    // The turn's settings carry it.
    let name = || {
        let log = records(&tmp.path().join("session/conversation.jsonl"));
        let started = log.iter().rev().find(|r| r["type"] == "started");
        started.unwrap()["settings"]["name"].clone()
    };
    assert_eq!(name(), "parser");
    // A session the run cannot continue keeps its name.
    let mismatched = support::output(lh(tmp.path()).args([
        "run",
        "--config",
        "config",
        "--session",
        "session",
        "--prompt",
        "p",
        "--model",
        "other",
        "--name",
        "renamed",
    ]));
    assert!(!mismatched.status.success());
    assert_eq!(name(), "parser");
    // The name is a label, never sent: the request holds the prompt alone.
    let requests = peer.finish();
    assert_eq!(
        sent(wire, &requests[0]).last().unwrap(),
        &("user".into(), "p".into())
    );
    // The grammar refuses a bad name before any turn runs, so nothing is
    // created and nothing is spent.
    let (tmp, peer) = fixture(vec![], json!({}));
    let bad = support::output(lh(tmp.path()).args([
        "run",
        "--config",
        "config",
        "--session",
        "session",
        "--prompt",
        "p",
        "--name",
        "bad\u{7}name",
    ]));
    assert_eq!(
        bad.status.code(),
        Some(2),
        "an invalid name is a grammar error"
    );
    assert!(!tmp.path().join("session").exists(), "nothing was written");
    assert!(peer.finish().is_empty(), "nothing was sent");
}

#[test]
fn a_scripted_run_resumes_a_session_by_id() {
    let wire = "chat_completions";
    let (tmp, peer) = fixture(
        vec![answer(wire, "first"), answer(wire, "second")],
        json!({}),
    );
    // A session under the sessions root, named as the UI would. The first
    // turn opens it by its directory, the way `:new` does.
    let sessions = tmp.path().join("state/lh/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let id = "abc_DEF-123";
    let first = support::output(lh(tmp.path()).args([
        "run",
        "--config",
        "config",
        "--session",
        sessions.join(id).to_str().unwrap(),
        "--prompt",
        "one",
        "--json",
    ]));
    support::succeeded(&first);
    // A script resumes it by id, exactly as the UI and `recover` do.
    let output = support::output(lh(tmp.path()).args([
        "run",
        "--config",
        "config",
        "--session-id",
        id,
        "--prompt",
        "two",
        "--json",
    ]));
    support::succeeded(&output);
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    // The second request carries the first turn's conversation.
    let second = sent(wire, &requests[1]);
    assert_eq!(second.last().unwrap(), &("user".into(), "two".into()));
    assert!(
        second
            .iter()
            .any(|(role, text)| role == "assistant" && text == "first"),
        "the session by id continued its own history"
    );
    // An unknown id fails without creating anything.
    let missing = support::output(lh(tmp.path()).args([
        "run",
        "--config",
        "config",
        "--session-id",
        "nope",
        "--prompt",
        "x",
    ]));
    assert_eq!(missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("UnknownSession"));
}

#[test]
fn a_chat_only_turn_compacts_at_the_next_prompt_without_losing_it() {
    for wire in ["chat_completions", "openai_responses"] {
        // No tool call at all: each reply ends its turn, so nothing but the
        // threshold can start a compaction.
        let replies = vec![
            reported(wire, &stream(wire, None), 100),
            answer(wire, "the summary"),
            answer(wire, "second answer"),
        ];
        let extra = json!({"wire":wire,"compact":"compact.md","resume":"resume.md",
            "compact_threshold":100});
        let (tmp, peer) = fixture(replies, extra);
        fs::write(tmp.path().join("compact.md"), "Summarize.").unwrap();
        fs::write(tmp.path().join("resume.md"), "Go on.").unwrap();
        let first = run(tmp.path(), "first");
        support::succeeded(&first);
        assert_eq!(
            kinds(&first, "compacting"),
            0,
            "nothing to compact yet: {wire}"
        );
        // The first turn left the context at the threshold. The next prompt
        // compacts before it is recorded, then asks it against the summary.
        let second = run(tmp.path(), "second");
        support::succeeded(&second);
        assert_eq!(kinds(&second, "compacting"), 1, "{wire}");
        let output = String::from_utf8_lossy(&second.stdout);
        assert!(
            output.contains(r#""content":"second answer""#),
            "the user is answered, not summarized: {output}"
        );
        let requests = peer.finish();
        // The first turn's request, the compaction, and the answered prompt.
        assert_eq!(requests.len(), 3, "{wire}");
        // The compaction request is the first turn's reply, results, and the
        // summary prompt; the user's second prompt follows the edit.
        assert_eq!(
            sent(wire, &requests[1]).last().unwrap(),
            &("user".into(), "Summarize.".into()),
            "{wire}"
        );
        let mut expected = sent(wire, &requests[0])[..1].to_vec();
        expected.push(("user".into(), "Summarize.".into()));
        expected.push(("assistant".into(), "the summary".into()));
        expected.push(("user".into(), "second".into()));
        assert_eq!(sent(wire, &requests[2]), expected, "{wire}");
        let records = records(&tmp.path().join("session/conversation.jsonl"));
        assert!(
            records.iter().any(|r| r["message"]["prompt"] == "compact"),
            "{wire}"
        );
        // The user's prompt survives the edit that dropped the first request.
        assert!(
            records.iter().any(|r| r["message"]["content"] == "second"),
            "{wire}"
        );
        assert!(
            !records.iter().any(|r| r["message"]["prompt"] == "resume"),
            "the user's own prompt asks it, so no resume prompt is sent: {wire}"
        );
    }
}

/// A reply whose answer arrives in one burst measured no rate: the span times
/// buffering, not the model, so decode is null rather than absurdly fast.
#[test]
fn a_burst_of_output_is_not_a_measured_decode_rate() {
    use std::{io::Write, net::TcpListener, thread};
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let tmp = support::tempdir();
    let dir = tmp.path().to_owned();
    let serving = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        support::read_request(&mut socket);
        let body = events(&[
            json!({"choices":[{"index":0,"delta":{"content":"a"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"content":"b"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":80}}),
        ]) + "data: [DONE]\n\n";
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        // Hold the whole answer back, then hand it over at once: this is what
        // a provider that flushed after server-side reasoning looks like.
        support::advance(&dir, Duration::from_secs(2));
        let _ = socket.write_all(format!("{head}{body}").as_bytes());
    });
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":endpoint,"model":"fixture",
            "allow_http":true,"policy":"policy","retry_max":0}),
    );
    policy(tmp.path(), "allow");
    let output = run_in(tmp.path());
    support::succeeded(&output);
    serving.join().unwrap();
    let attempt = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|event| event["type"] == "attempt")
        .unwrap();
    assert_eq!(
        attempt["speed"]["decode"],
        Value::Null,
        "a burst is not a measurement: {attempt}"
    );
}

#[test]
fn llama_cpp_timings_give_the_attempt_its_speed() {
    let stream = events(&[
        json!({"choices":[{"index":0,"delta":{"content":"finished"},"finish_reason":"stop"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":9},
            "timings":{"cache_n":900,"prompt_n":100,"prompt_ms":125.2,"predicted_n":9,"predicted_ms":200.0}}),
    ]) + "data: [DONE]\n\n";
    let (tmp, peer) = fixture(vec![response(&stream)], json!({}));
    let output = run_in(tmp.path());
    support::succeeded(&output);
    let attempt = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|event| event["type"] == "attempt")
        .unwrap();
    assert_eq!(
        attempt["timings"],
        json!({"encode":{"tokens":100,"ms":125,"measured":false},
            "decode":{"tokens":9,"ms":200,"measured":false}})
    );
    peer.finish();
}
