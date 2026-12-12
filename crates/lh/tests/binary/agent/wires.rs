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
        let mut profile = lh_testkit::profile("fixture", &url);
        profile["model"]["provider"]["wire"] = json!(wire);
        profile["model"]["provider"]["allow_http"] = json!(true);
        profile["model"]["provider"]["api_key_command"] = json!("printf synthetic-key");
        profile["policy"] = allow();
        configure(tmp.path(), profile);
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
                Some("status") => down["event"]["data"]["status"]["phase"]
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
        // What the session works with comes first, and then the prompt.
        let note = text(&input[0]);
        assert!(note.as_str().unwrap().starts_with("[`shell`: "), "{note}");
        assert_eq!(text(&input[1]), "fixture");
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
/// Each request repeats the one before and only appends, across restarts too,
/// so prefix caches keep hitting. Equal values encode to equal bytes: object
/// keys are sorted.
#[test]
fn a_view_call_sends_its_file_and_a_later_turn_needs_it_unchanged() {
    let png = lh_testkit::png();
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
            json!({"model":{"provider":{"wire":wire},"media":["image/png"]}}),
        );
        let dir = tmp.path();
        fs::write(dir.join("shot.png"), &png).unwrap();
        lh_testkit::succeeded(&run(dir, "look"));
        let session = crate::command::path(dir, "session");
        let legacy: Vec<_> = (fs::read_dir(&session).unwrap())
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().contains("/media-"))
            .collect();
        assert!(legacy.is_empty(), "legacy media- files should not exist");
        let digest = lh_core::digest::hex(&lh_host::file::sha256(&png));
        let stored = [session.join("objects").join(digest)];
        assert_eq!(fs::read(&stored[0]).unwrap(), png);
        // The adapter can rediscover this single real session after restart.
        crate::command::stop(dir);
        lh_testkit::succeeded(&run(dir, "again"));
        let output = run(dir, "too big");
        let fix = format!("the conversation holds 1 file(s), {} bytes", png.len());
        assert!(stderr(&output).contains(fix.as_str()), "{}", stderr(&output));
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
            "chat_completions" => (&body["messages"], &body["messages"][6]),
            "anthropic_messages" => (&body["messages"], &body["messages"][3]),
            _ => (&body["input"], &body["input"][5]["output"]),
        };
        assert!(viewed.to_string().contains(url), "{input}");
        let label = format!("attached: image/png 1x1, {} bytes\\n[stderr]\\nnoise", png.len());
        assert!(input.to_string().contains(label.as_str()), "{input}");
        // Changed or missing files stop the request before it is sent.
        let fails = |name: &str| {
            let output = run(dir, "once more");
            let (stdout, stderr) = (stdout(&output), stderr(&output));
            assert!(!output.status.success());
            assert!(stderr.contains(name) && stderr.contains(fix.as_str()), "{stderr}");
            assert!(!stdout.contains("config changed:"), "{stdout}");
            assert!(!stderr.contains("config changed:"), "{stderr}");
            assert!(
                stderr.contains(stored[0].file_name().unwrap().to_str().unwrap()),
                "{stderr}"
            );
        };
        fs::write(&stored[0], b"changed").unwrap();
        fails("MediaChanged");
        fs::remove_file(&stored[0]).unwrap();
        fails("MissingMedia");
    }
}

/// A request the provider would not read: a 400 whose body names the request
/// as invalid, as one refusing a file does.
fn refused_reply() -> Vec<u8> {
    let body = json!({
        "error": {"type": "invalid_request_error", "message": "invalid PNG image"},
    })
    .to_string();

    format!(
        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// A file a provider refuses is withheld from every request after it: the
/// request that carried it goes once more without it, saying where it would
/// have been, and no later turn sends it again.
#[test]
fn each_wire_withholds_a_file_its_provider_refuses() {
    let png = lh_testkit::png();
    for wire in WIRES {
        let calls = json!([view(0, "call-1", "sh -c 'cat shot.png'")]);
        let (tmp, peer) = fixture(
            vec![
                response(&stream(wire, Some(calls))),
                refused_reply(),
                response(&stream(wire, None)),
                response(&stream(wire, None)),
            ],
            json!({"model":{"provider":{"wire":wire},"media":["image/png"]}}),
        );
        let dir = tmp.path();
        fs::write(dir.join("shot.png"), &png).unwrap();
        lh_testkit::succeeded(&run(dir, "look"));
        lh_testkit::succeeded(&run(dir, "once more"));

        // The log says which file, and what the provider said of it.
        let log = log(dir);
        let withheld = of_type(&log, "withheld");
        assert_eq!(withheld.len(), 1, "{wire}");
        let digest = lh_core::digest::hex(&lh_host::file::sha256(&png));
        assert_eq!(withheld[0]["files"][0]["sha256"], json!(digest), "{wire}");
        let detail = withheld[0]["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("invalid PNG image"), "{wire}: {detail}");

        // The request that carries it was refused; the retry without it was
        // taken, and the turn after it sent no file again.
        let requests = peer.finish();
        assert_eq!(requests.len(), 4, "{wire}");
        let statuses: Vec<_> = (of_type(&log, "attempt").iter())
            .map(|attempt| attempt["http_status"].clone())
            .collect();
        assert_eq!(
            statuses,
            [json!(200), json!(400), json!(200), json!(200)],
            "{wire}"
        );
        let url = match wire {
            "anthropic_messages" => "iVBORw0KGgo",
            _ => "data:image/png;base64,iVBORw0KGgo",
        };
        assert!(body(&requests[1]).to_string().contains(url), "{wire}");
        for after in [body(&requests[2]), body(&requests[3])] {
            let sent = after.to_string();
            assert!(!sent.contains(url), "{wire}: {sent}");
        }
        let said = body(&requests[2]).to_string();
        assert!(
            said.contains("image withheld: the request that carried it was refused (400)"),
            "{wire}: {said}"
        );
    }
}

#[test]
fn a_view_call_without_a_file_says_why() {
    for wire in WIRES {
        let calls = json!([
            view(0, "call-1", "printf 'usage: x'"),
            view(1, "call-2", "exit 3"),
            view(2, "call-3", "cat shot.png")
        ]);
        let (tmp, peer) = fixture(
            vec![
                response(&stream(wire, Some(calls))),
                response(&stream(wire, None)),
            ],
            json!({"model":{"provider":{"wire":wire},"media":["image/jpeg"]}}),
        );
        fs::write(tmp.path().join("shot.png"), lh_testkit::png()).unwrap();
        lh_testkit::succeeded(&run(tmp.path(), "look"));
        let sent = body(&peer.finish()[1]).to_string();
        let refused = r#"no file attached: stdout is not JPEG: convert it; it starts \"usage: x\""#;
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
        assert!(
            sent.contains("stdout is PNG; this model takes JPEG: convert it"),
            "{sent}"
        );
        assert_eq!(
            errors,
            [
                Some(json!("stdout is not JPEG: convert it")),
                None,
                Some(json!("stdout is PNG; this model takes JPEG: convert it"))
            ]
        );
    }
}

#[test]
fn a_view_of_a_loaded_value_needs_no_command() {
    for wire in WIRES {
        let calls = json!([
            tool_call(
                0,
                "bytes",
                "shell",
                json!({"command":"cat shot.png","store":"picture"})
            ),
            tool_call(1, "look", "shell", json!({"read":"picture","view":true})),
        ]);
        let (tmp, peer) = fixture(
            vec![
                response(&stream(wire, Some(calls))),
                response(&stream(wire, None)),
            ],
            json!({"model":{"provider":{"wire":wire},"media":["image/png"]}}),
        );
        fs::write(tmp.path().join("shot.png"), lh_testkit::png()).unwrap();
        lh_testkit::succeeded(&run(tmp.path(), "look at a value"));
        let requests = peer.finish();
        let sent = body(&requests[1]).to_string();
        assert!(sent.contains("iVBORw0KGgo"), "{sent}");
        let records = log(tmp.path());
        let files: Vec<_> = records
            .iter()
            .filter_map(|record| record["message"]["files"].as_array())
            .flatten()
            .collect();
        assert_eq!(files.len(), 1);
    }
}
