#[test]
fn each_wire_executes_and_continues_with_recorded_output() {
    for wire in WIRES {
        let streamed = |calls| {
            let raw = stream(wire, calls);
            if wire != "openai_responses" {
                return raw;
            }
            // The general fixture carries final tool items, not argument
            // deltas. Include real streamed arguments for this phase check.
            let mut values = Vec::new();
            for data in raw.lines().filter_map(|line| line.strip_prefix("data: ")) {
                let value: Value = serde_json::from_str(data).unwrap();
                if value["type"] == "response.output_item.done"
                    && value["item"]["type"] == "function_call"
                {
                    values.push(json!({"type":"response.function_call_arguments.delta",
                        "output_index":value["output_index"], "delta":value["item"]["arguments"]}));
                }
                values.push(value);
            }
            events(&values)
        };
        let first = "sh -c 'printf result-token; printf artifact > marker; printf x >> counter'";
        let second = "sh -c 'printf second-token; printf y >> counter'";
        let replies = vec![
            response(&streamed(Some(json!([call(0, "call-1", first)])))),
            response(&streamed(None)),
            response(&streamed(Some(json!([call(0, "call-2", second)])))),
            response(&streamed(None)),
        ];
        let tmp = lh_testkit::tempdir();
        let peer = Peer::start(replies);
        let url = format!("{}/model", peer.url);
        configure(
            tmp.path(),
            json!({"endpoint":url,"model":"fixture","wire":wire,"allow_http":true,"policy":allow(),
                "api_key_command":"printf synthetic-key"}),
        );
        let dir = tmp.path();
        let output = run(dir, "fixture");
        lh_testkit::succeeded(&output);
        assert_eq!(read(dir, "marker"), b"artifact");
        assert_eq!(read(dir, "session/tool-0.bin"), b"result-token");
        let mode = fs::metadata(crate::command::path(dir, "session"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
        // Tool-only and text replies both transition once, before accounting.
        let phases: Vec<_> = stdout(&output)
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter_map(|down| match down["event"]["type"].as_str() {
                Some("status") => down["event"]["data"]["phase"]
                    .as_str()
                    .filter(|phase| ["requested", "generating"].contains(phase))
                    .map(str::to_owned),
                Some("record") if down["event"]["data"]["record"]["type"] == "attempt" => {
                    Some("attempt".into())
                }
                _ => None,
            })
            .collect();
        let phase = ["requested", "generating", "attempt"];
        assert_eq!(phases, [phase, phase].concat(), "{wire}");
        let original = read(dir, "session/conversation.jsonl");
        let continued = run(dir, "second user turn");
        lh_testkit::succeeded(&continued);
        assert!(stdout(&continued).contains("\"type\":\"started\""));
        assert!(read(dir, "session/conversation.jsonl").starts_with(&original));
        assert_eq!(read(dir, "session/tool-0.bin"), b"result-token");
        assert_eq!(read(dir, "session/tool-1.bin"), b"second-token");
        // Each reply's state records where it came from. Chat's streams here
        // carry no reasoning, so its replies have no state.
        let states: Vec<_> = (log(dir).iter())
            .map(|r| r["message"]["provider_state"].clone())
            .filter(|state| !state.is_null())
            .collect();
        assert_eq!(states.len(), if wire == "chat_completions" { 0 } else { 4 });
        for state in states {
            assert_eq!(
                [&state["endpoint"], &state["wire"], &state["model"]],
                [&json!(url), &json!(wire), &json!("fixture")]
            );
        }
        let requests = peer.finish();
        assert_eq!(requests.len(), 4);
        assert!(String::from_utf8_lossy(&requests[1].body).contains("result-token"));
        assert_prefix_stable(wire, &requests);
        let body = body(&requests[2]);
        // The system message is the user's instructions alone: nothing of the
        // session, its working directory, or the system is injected. On
        // Responses it is `instructions`; on Claude, `system`.
        let (system, input) = match wire {
            "chat_completions" => {
                let messages = body["messages"].as_array().unwrap();
                (&messages[0]["content"], &messages[1..])
            }
            "openai_responses" => (
                &body["instructions"],
                &body["input"].as_array().unwrap()[..],
            ),
            _ => (
                &body["system"][0]["text"],
                &body["messages"].as_array().unwrap()[..],
            ),
        };
        let instructions = include_str!("../../../../config/src/prompts/instructions.md");
        assert_eq!(system.as_str().unwrap(), instructions.trim_end());
        let text = |message: &Value| match &message["content"] {
            Value::Array(blocks) => blocks[0]["text"].clone(),
            content => content.clone(),
        };
        assert_eq!(text(&input[0]), "fixture");
        assert_eq!(text(input.last().unwrap()), "second user turn");
        let outputs = (original.split(|&b| b == b'\n').filter(|l| !l.is_empty()))
            .map(|l| serde_json::from_slice::<Value>(l).unwrap())
            .filter_map(|r| r["message"]["provider_state"]["output"].as_array().cloned())
            .collect::<Vec<_>>();
        if wire == "anthropic_messages" {
            // Each reply goes back as it came, its thinking signed and whole.
            let replies: Vec<_> = (input.iter())
                .filter(|m| m["role"] == "assistant")
                .map(|m| m["content"].as_array().unwrap().clone())
                .collect();
            assert_eq!(replies, outputs);
            assert_eq!(replies[0][0]["signature"], "synthetic-signature");
            // Claude takes its key and version in headers of its own.
            let head = requests[0].head.to_ascii_lowercase();
            assert!(head.contains("x-api-key: synthetic-key"));
            assert!(head.contains("anthropic-version: 2023-06-01"));
            assert!(!head.contains("authorization"));
        }
        if wire == "openai_responses" {
            let replay: Vec<_> = input
                .iter()
                .filter(|v| v.get("id").is_some())
                .cloned()
                .collect();
            assert_eq!(replay, outputs.concat());
            assert_eq!(replay[0]["encrypted_content"], "opaque-synthetic-reasoning");
        }
        let first = lh_testkit::body(&requests[0]);
        assert_eq!(first["model"], "fixture");
        if wire == "chat_completions" {
            let tool = &first["tools"][0]["function"];
            assert_eq!(tool["parameters"]["required"], json!([]));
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
        assert_eq!(prompts(&crate::command::path(dir, "session")), 2);
        assert_eq!(read(dir, "counter"), b"xy");
    }
}
/// A synthetic 1x1 PNG, with chunks the reader skips.
fn png() -> Vec<u8> {
    let chunk = |kind: &[u8], data: &[u8]| {
        [&(data.len() as u32).to_be_bytes()[..], kind, data, &[0; 4]].concat()
    };
    let header = chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]);
    [
        &b"\x89PNG\r\n\x1a\n"[..],
        &header,
        &chunk(b"IDAT", b"x"),
        &chunk(b"IEND", b""),
    ]
    .concat()
}
fn media(dir: &Path) -> (Value, PathBuf) {
    let log = log(dir);
    let media = log
        .iter()
        .find(|r| r["message"]["files"].is_array())
        .unwrap();
    let hash = media["message"]["files"][0]["sha256"].as_str().unwrap();
    let artifact = dir.join(format!("session/media-{hash}.png"));
    (media.clone(), artifact)
}
/// Each request repeats the one before and only appends, across restarts too,
/// so prefix caches keep hitting. Equal values encode to equal bytes: object
/// keys are sorted.
#[test]
#[ignore = "gap: G01 media view/preflight and opaque media replay differ"]
fn a_view_call_sends_its_file_and_a_later_turn_needs_it_unchanged() {
    let png = png();
    for wire in WIRES {
        let calls = json!([
            view(0, "call-1", "sh -c 'cat shot.png; printf noise >&2'"),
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
        let dir = tmp.path();
        fs::write(dir.join("shot.png"), &png).unwrap();
        lh_testkit::succeeded(&run(dir, "look"));
        let session = crate::command::path(dir, "session");
        let stored: Vec<_> = (fs::read_dir(&session).unwrap())
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().contains("/media-"))
            .collect();
        assert_eq!(stored.len(), 1);
        assert_eq!(fs::read(&stored[0]).unwrap(), png);
        lh_testkit::succeeded(&run(dir, "again"));
        let output = run(dir, "too big");
        let fix = format!(
            "lh: the conversation holds files: open it with `lh --config config --session {}` and remove them with Esc",
            session.display()
        );
        assert!(stderr(&output).contains(&fix));
        let requests = peer.finish();
        assert_eq!(requests.len(), 4);
        assert_prefix_stable(wire, &requests);
        let body = body(&requests[1]);
        let url = match wire {
            "anthropic_messages" => "iVBORw0KGgo",
            _ => "data:image/png;base64,iVBORw0KGgo",
        };
        // Chat and Claude send the file in a user message after the batch.
        let (input, viewed) = match wire {
            "chat_completions" => (&body["messages"], &body["messages"][5]),
            "anthropic_messages" => (&body["messages"], &body["messages"][2]),
            _ => (&body["input"], &body["input"][4]["output"]),
        };
        assert!(viewed.to_string().contains(url), "{input}");
        let label = "attached: image/png 1x1, 58 bytes\\n\\nnoise";
        assert!(input.to_string().contains(label));
        // So does a stored file changed, gone, or of a type the profile no
        // longer takes; each stops the request before it is sent.
        let fails = |name: &str| {
            let output = run(dir, "once more");
            let (stdout, stderr) = (stdout(&output), stderr(&output));
            assert!(!output.status.success());
            assert!(stderr.contains(name) && stderr.contains(&fix), "{stderr}");
            if name == "UnsupportedMedia" {
                let note = "changes tools; cannot send: UnsupportedMedia";
                assert!(stdout.contains(note), "{stdout}");
            } else {
                assert!(!stdout.contains("config changed:"), "{stdout}");
                assert!(!stderr.contains("config changed:"), "{stderr}");
            }
        };
        fs::write(&stored[0], b"changed").unwrap();
        fails("MediaChanged");
        fs::remove_file(&stored[0]).unwrap();
        fails("MissingMedia");
        let config = fs::read_to_string(dir.join("config")).unwrap();
        fs::write(
            dir.join("config"),
            config.replace("image/png", "image/jpeg"),
        )
        .unwrap();
        fails("UnsupportedMedia");
    }
}
fn with_native(dir: &Path, url: &str, profile: Value) -> Value {
    let mut config = config_of(dir);
    config["default"] = json!("fixture");
    config["profiles"]["native"] = json!({"endpoint":url,"model":"native-fixture",
        "wire":"anthropic_messages","max_tokens":1024});
    (config["profiles"]["native"].as_object_mut().unwrap())
        .extend(profile.as_object().unwrap().clone());
    write(&dir.join("config"), &config);
    config
}
#[test]
#[ignore = "gap: G01 media view/preflight and opaque media replay differ"]
fn persisted_chat_calls_and_viewed_media_project_only_on_the_native_request() {
    let ids = ["functions.shell:0", "lh_0e09fe379e5a69a5"];
    let mapped = ["lh_0e09fe379e5a69a5", "lh_c5136db9eb11ec73"];
    let calls = json!([
        view(0, ids[0], "sh -c 'cat shot.png; printf x >> counter'"),
        call(1, ids[1], "sh -c 'printf prior-work; printf y >> counter'")
    ]);
    let end = json!({"delta":{"tool_calls":calls},"finish_reason":"tool_calls"});
    let (tmp, source) = fixture(
        vec![
            response(&thought("source-signature", end)),
            answer("chat_completions", "source answer"),
        ],
        json!({"media":["image/png"],"extra_body":{"cache_control":{"type":"ephemeral","ttl":"1h"}}}),
    );
    let dir = tmp.path();
    let work = "sh -c 'printf native-result; printf z >> counter'";
    let native = Peer::start(vec![
        response(&stream(
            "anthropic_messages",
            Some(json!([call(0, "native-work", work)])),
        )),
        answer("anthropic_messages", "native answer"),
        answer("anthropic_messages", "later answer"),
    ]);
    with_native(
        dir,
        &native.url,
        json!({"media":["image/png"],"extra_body":{}}),
    );
    fs::write(dir.join("shot.png"), png()).unwrap();
    lh_testkit::succeeded(&run(dir, "look at the source image"));
    let source = source.stop();
    assert_eq!(source.len(), 2);
    assert_prefix_stable("chat_completions", &source);
    let source_body = body(&source[1]);
    let source_calls = source_body["messages"][2]["tool_calls"].as_array().unwrap();
    assert_eq!(
        [&source_calls[0]["id"], &source_calls[1]["id"]],
        ids.map(Value::from).each_ref()
    );
    let before = read(dir, "session/conversation.jsonl");
    let (media, artifact) = media(dir);
    assert_eq!(fs::read(&artifact).unwrap(), png());
    let switched = run_with(dir, "continue natively", &["--profile", "native"]);
    lh_testkit::succeeded(&switched);
    let stderr = stderr(&switched);
    assert!(
        stderr.contains("; leaves out reasoning from 1 reply"),
        "{stderr}"
    );
    lh_testkit::succeeded(&run(dir, "one more native turn"));
    assert!(read(dir, "session/conversation.jsonl").starts_with(&before));
    assert_eq!(read(dir, "counter"), b"xyz");
    assert_eq!(fs::read(&artifact).unwrap(), png());
    let requests = native.stop();
    assert_eq!(requests.len(), 3, "the destination tool runs once");
    let first = body(&requests[0]);
    let messages = first["messages"].as_array().unwrap();
    let calls = messages[1]["content"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    for (call, id) in calls.iter().zip(mapped) {
        assert_eq!(
            [&call["type"], &call["id"]],
            [&json!("tool_use"), &json!(id)]
        );
    }
    // The two results precede the file label and image, all in one user
    // message, including after loading the original Chat log in a new process.
    let results = messages[2]["content"].as_array().unwrap();
    let kinds: Vec<_> = results
        .iter()
        .map(|b| b["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["tool_result", "tool_result", "text", "image"]);
    assert_eq!(results[0]["tool_use_id"], mapped[0]);
    assert_eq!(results[1]["tool_use_id"], mapped[1]);
    assert!(
        results[1]["content"]
            .as_str()
            .unwrap()
            .contains("prior-work")
    );
    assert_eq!(
        results[2]["text"],
        format!("call {}: image/png 1x1, 58 bytes", mapped[0])
    );
    assert_eq!(results[3]["source"]["media_type"], "image/png");
    assert!(
        results[3]["source"]["data"]
            .as_str()
            .unwrap()
            .starts_with("iVBORw0KGgo")
    );
    let first = first.to_string();
    for sent in [
        "look at the source image",
        "source answer",
        "continue natively",
    ] {
        assert!(first.contains(sent), "{sent}");
    }
    assert!(!first.contains("source-signature"));
    assert!(tool_result(&requests[1], "native-work").contains("native-result"));
    assert_prefix_stable("anthropic_messages", &requests);
    let after = log(dir);
    assert!(after.contains(&media), "stored media metadata is unchanged");
    let uses: Vec<_> = (after.iter())
        .filter_map(|r| r["message"]["tool_calls"].as_array())
        .flatten()
        .map(|call| call["id"].as_str().unwrap())
        .collect();
    let results: Vec<_> = (after.iter())
        .filter_map(|r| r["message"]["tool_call_id"].as_str())
        .collect();
    assert_eq!(uses, [ids[0], ids[1], "native-work"]);
    assert_eq!(
        results, uses,
        "native-only ID mapping never rewrites the log"
    );
    let attempts = of_type(&after, "attempt");
    assert_eq!(attempts.len(), 5);
    for attempt in &attempts[2..] {
        assert_eq!(attempt["unsent_thinking"], 1, "{attempt}");
    }
}

#[test]
#[ignore = "gap: G01 media view/preflight and opaque media replay differ"]
fn explicit_profile_media_preflight_refuses_before_any_log_write_or_request() {
    let (tmp, source) = fixture(
        vec![
            response(&chat(Some(json!([view(0, "view", "cat shot.png")])))),
            response(&chat(None)),
        ],
        json!({"media":["image/png"]}),
    );
    let dir = tmp.path();
    // Surplus replies let a broken preflight finish rather than hang; neither
    // destination request is permitted, and no response body belongs in a note.
    let native = Peer::start(vec![
        answer("anthropic_messages", "provider-body-sentinel");
        2
    ]);
    let mut config = with_native(dir, &native.url, json!({"media":["image/jpeg"]}));
    fs::write(dir.join("shot.png"), png()).unwrap();
    lh_testkit::succeeded(&run(dir, "retain this image"));
    assert_eq!(source.stop().len(), 2);
    let original = read(dir, "session/conversation.jsonl");
    let (_, artifact) = media(dir);
    let mut outputs = Vec::new();
    for error in ["UnsupportedMedia", "MissingMedia"] {
        if error == "MissingMedia" {
            config["profiles"]["native"]["media"] = json!(["image/png"]);
            write(&dir.join("config"), &config);
            fs::remove_file(&artifact).unwrap();
        }
        let output = run_with(dir, "must not be appended", &["--profile", "native"]);
        let unchanged = read(dir, "session/conversation.jsonl") == original;
        if error == "UnsupportedMedia" {
            assert_eq!(fs::read(&artifact).unwrap(), png());
        } else {
            assert!(!artifact.exists(), "preflight never repairs retained media");
        }
        outputs.push((error, output, unchanged));
    }
    assert!(
        native.stop().is_empty(),
        "preflight must send no destination request"
    );
    for (error, output, unchanged) in outputs {
        assert_eq!(output.status.code(), Some(1), "{error}");
        let stderr = stderr(&output);
        assert!(stderr.contains(error), "{stderr}");
        assert!(!stderr.contains("profile native:"), "{stderr}");
        assert!(!stderr.contains("provider-body-sentinel"), "{stderr}");
        assert!(
            unchanged,
            "{error}: settings, frame and history must stay byte-exact"
        );
    }
    assert_eq!(read(dir, "session/conversation.jsonl"), original);
}

#[test]
#[ignore = "gap: G01 media view/preflight and opaque media replay differ"]
fn a_view_call_without_a_file_says_why() {
    for wire in WIRES {
        let calls = json!([
            view(0, "call-1", "printf 'usage: x'"),
            view(1, "call-2", "exit 3")
        ]);
        let (tmp, peer) = fixture(
            vec![
                response(&stream(wire, Some(calls))),
                response(&stream(wire, None)),
            ],
            json!({"wire":wire,"media":["image/png"]}),
        );
        lh_testkit::succeeded(&run(tmp.path(), "look"));
        let sent = body(&peer.finish()[1]).to_string();
        let refused = r#"no file attached: stdout is not PNG: convert it; it starts \"usage: x\""#;
        assert!(sent.contains(refused), "{sent}");
        assert!(
            sent.contains("exit 3\\nno file attached: the command failed"),
            "{sent}"
        );
        // The record keeps why a call that succeeded gave no file.
        let errors: Vec<_> = (log(tmp.path()).iter())
            .filter_map(|r| r["message"]["result"].as_object())
            .map(|result| result.get("error").cloned())
            .collect();
        assert_eq!(errors, [Some(json!("stdout is not PNG: convert it")), None]);
    }
}
