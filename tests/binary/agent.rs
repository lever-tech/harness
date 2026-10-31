use crate::lh;
use lh_testkit::{
    Peer, assert_prefix_stable, body, call, chat, events, exited, records, response, responses,
    stream, write,
};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, time::Duration};

/// Further attempts per model call, which no config changes.
const RETRIES: usize = ::lh_config::settings::RETRY_MAX as usize;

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
    lh_testkit::output(lh(dir).args(turn("config", "./session", prompt)))
}
/// Write `dir/config` from a flat single-profile configuration.
/// Claude needs a reply limit; fixtures that set none get one. Commands run
/// through the POSIX shell, so a machine without bash runs these tests too:
/// the shipped default bash is one test's subject, not every fixture's.
fn configure(dir: &Path, mut config: Value) {
    if config["wire"] == "anthropic_messages" && config.get("max_tokens").is_none() {
        config["max_tokens"] = 1024.into();
    }
    config
        .as_object_mut()
        .unwrap()
        .entry("environment")
        .or_insert(json!(["/bin/sh", "-c"]));
    write(&dir.join("config"), lh_testkit::config(config));
}
/// A policy that lets the fixtures' commands run: one `sh -c` script in quotes,
/// or a plain command whose arguments do not chain, redirect, or expand.
/// The built-in compaction prompt, for a config that sets no `compact`.
const COMPACT: &str = include_str!("../../crates/lh-host/src/prompts/compact.md");
fn allow() -> Value {
    // Commands may read a saved output: a rule sees it as `< "NAME"`.
    let commands = r#"sh -c '[^']*'|(pwd|printf|true|echo|sleep|cat|exit)( [^;&|<>$`()
]*)?( < "\w+")?"#;
    json!({"shell": {(commands): "allow"}})
}
#[test]
fn each_wire_executes_and_continues_with_recorded_output() {
    for wire in ["chat_completions", "openai_responses", "anthropic_messages"] {
        let tmp = lh_testkit::tempdir();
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
        let peer = Peer::start(vec![
            response(&streamed(Some(json!([call(
                0,
                "call-1",
                "sh -c 'printf result-token; printf artifact > marker; printf x >> counter'"
            )])))),
            response(&streamed(None)),
            response(&streamed(Some(json!([call(
                0,
                "call-2",
                "sh -c 'printf second-token; printf y >> counter'"
            )])))),
            response(&streamed(None)),
        ]);
        configure(
            tmp.path(),
            json!({"version":1,"endpoint":format!("{}/model",peer.url),"model":"fixture","wire":wire,"allow_http":true,"policy":allow(),
                "api_key_command":"printf synthetic-key"}),
        );
        let output = run(tmp.path(), "fixture");
        lh_testkit::succeeded(&output);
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
        // Tool-only and text replies both transition once, before accounting.
        let emitted: Vec<Value> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let phases: Vec<_> = emitted
            .iter()
            .filter_map(|event| event["type"].as_str())
            .filter(|kind| ["requested", "generating", "attempt"].contains(kind))
            .collect();
        assert_eq!(
            phases,
            [
                "requested",
                "generating",
                "attempt",
                "requested",
                "generating",
                "attempt"
            ],
            "{wire}"
        );
        let original = fs::read(tmp.path().join("session/conversation.jsonl")).unwrap();
        let continued = run(tmp.path(), "second user turn");
        lh_testkit::succeeded(&continued);
        assert!(String::from_utf8_lossy(&continued.stdout).contains("\"type\":\"started\""));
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
        // Each reply's state records where it came from. Chat's streams here
        // carry no reasoning, so its replies have no state.
        let states: Vec<_> = records(&tmp.path().join("session/conversation.jsonl"))
            .iter()
            .map(|r| r["message"]["provider_state"].clone())
            .filter(|state| !state.is_null())
            .collect();
        assert_eq!(states.len(), if wire == "chat_completions" { 0 } else { 4 });
        for state in states {
            assert_eq!(state["endpoint"], format!("{}/model", peer.url));
            assert_eq!(state["wire"], wire);
            assert_eq!(state["model"], "fixture");
        }
        let requests = peer.finish();
        assert_eq!(requests.len(), 4);
        assert!(String::from_utf8_lossy(&requests[1].body).contains("result-token"));
        assert_prefix_stable(wire, &requests);
        let body: Value = serde_json::from_slice(&requests[2].body).unwrap();
        // The system message is the user's instructions alone: nothing about
        // the session, its working directory, or the system is injected. On
        // Responses it is the `instructions`; on Claude, the `system`.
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
        let instructions = include_str!("../../crates/lh-config/src/prompts/instructions.md");
        assert_eq!(system.as_str().unwrap(), instructions.trim_end());
        let text = |message: &Value| match &message["content"] {
            Value::Array(blocks) => blocks[0]["text"].clone(),
            content => content.clone(),
        };
        assert_eq!(text(&input[0]), "fixture");
        assert_eq!(text(input.last().unwrap()), "second user turn");
        if wire == "anthropic_messages" {
            // Each reply goes back as it came, its thinking signed and whole.
            let original = String::from_utf8(original.clone()).unwrap();
            let outputs: Vec<_> = (original.lines())
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .filter_map(|r| r["message"]["provider_state"]["output"].as_array().cloned())
                .collect();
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
/// A synthetic 1x1 PNG, with chunks the reader skips.
fn png() -> Vec<u8> {
    let chunk = |kind: &[u8], data: &[u8]| {
        [&(data.len() as u32).to_be_bytes()[..], kind, data, &[0; 4]].concat()
    };
    [
        &b"\x89PNG\r\n\x1a\n"[..],
        &chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]),
        &chunk(b"IDAT", b"x"),
        &chunk(b"IEND", b""),
    ]
    .concat()
}
/// Each request repeats the one before it and only adds to its end, across
/// process restarts too, so prefix caches keep hitting. Equal values encode to
/// equal bytes: object keys are sorted.
#[test]
fn a_view_call_sends_its_file_and_a_later_turn_needs_it_unchanged() {
    let png = png();
    for wire in ["chat_completions", "openai_responses", "anthropic_messages"] {
        let view =
            json!({"command":"sh -c 'cat shot.png; printf noise >&2'","view":true}).to_string();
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
        lh_testkit::succeeded(&run(tmp.path(), "look"));
        let session = tmp.path().join("session");
        let stored: Vec<_> = (fs::read_dir(&session).unwrap())
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().contains("/media-"))
            .collect();
        assert_eq!(stored.len(), 1);
        assert_eq!(fs::read(&stored[0]).unwrap(), png);
        lh_testkit::succeeded(&run(tmp.path(), "again"));
        // A provider's refusal says how to remove the files.
        let output = run(tmp.path(), "too big");
        let fix = format!(
            "lh: the conversation holds files: open it with `lh --config config --session {}` and remove them with Esc",
            session.display()
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains(&fix));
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
            let stdout = String::from_utf8_lossy(&output.stdout);
            if name == "UnsupportedMedia" {
                assert!(
                    stdout.contains("changes tools; cannot send: UnsupportedMedia"),
                    "{stdout}",
                );
            } else {
                assert!(!stdout.contains("config changed:"), "{stdout}");
                assert!(!stderr.contains("config changed:"), "{stderr}");
            }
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
#[test]
fn persisted_chat_calls_and_viewed_media_project_only_on_the_native_request() {
    let ids = ["functions.shell:0", "lh_0e09fe379e5a69a5"];
    let mapped = ["lh_0e09fe379e5a69a5", "lh_c5136db9eb11ec73"];
    let mut view = call(0, ids[0], "sh -c 'cat shot.png; printf x >> counter'");
    view["function"]["arguments"] = json!({
        "command":"sh -c 'cat shot.png; printf x >> counter'","view":true
    })
    .to_string()
    .into();
    let calls = json!([
        view,
        call(1, ids[1], "sh -c 'printf prior-work; printf y >> counter'")
    ]);
    let signed = thought(
        "source-signature",
        json!({"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}),
    );
    let (tmp, source) = fixture(
        vec![
            response(&signed),
            answer("chat_completions", "source answer"),
        ],
        json!({"media":["image/png"],"extra_body":{"cache_control":{"type":"ephemeral","ttl":"1h"}}}),
    );
    let native = Peer::start(vec![
        response(&stream(
            "anthropic_messages",
            Some(json!([call(
                0,
                "native-work",
                "sh -c 'printf native-result; printf z >> counter'"
            )])),
        )),
        answer("anthropic_messages", "native answer"),
        answer("anthropic_messages", "later answer"),
    ]);
    let mut config: Value =
        serde_json::from_slice(&fs::read(tmp.path().join("config")).unwrap()).unwrap();
    config["default"] = json!("fixture");
    config["profiles"]["native"] = json!({"endpoint":native.url,"model":"native-fixture",
        "wire":"anthropic_messages","max_tokens":1024,"media":["image/png"],"extra_body":{}});
    write(&tmp.path().join("config"), config);
    fs::write(tmp.path().join("shot.png"), png()).unwrap();
    lh_testkit::succeeded(&run(tmp.path(), "look at the source image"));
    let source = source.stop();
    assert_eq!(source.len(), 2);
    assert_prefix_stable("chat_completions", &source);
    let source_body = body(&source[1]);
    let source_calls = source_body["messages"][2]["tool_calls"].as_array().unwrap();
    assert_eq!(source_calls[0]["id"], ids[0]);
    assert_eq!(source_calls[1]["id"], ids[1]);
    let log = tmp.path().join("session/conversation.jsonl");
    let before = fs::read(&log).unwrap();
    let old = records(&log);
    let media = old
        .iter()
        .find(|r| r["message"]["files"].is_array())
        .unwrap();
    let hash = media["message"]["files"][0]["sha256"].as_str().unwrap();
    let artifact = tmp.path().join(format!("session/media-{hash}.png"));
    assert_eq!(fs::read(&artifact).unwrap(), png());
    let switched = lh_testkit::output(
        lh(tmp.path())
            .args(turn("config", "./session", "continue natively"))
            .args(["--profile", "native"]),
    );
    lh_testkit::succeeded(&switched);
    let stderr = String::from_utf8_lossy(&switched.stderr);
    assert!(
        stderr.contains("; leaves out reasoning from 1 reply"),
        "{stderr}"
    );
    lh_testkit::succeeded(&run(tmp.path(), "one more native turn"));
    assert!(fs::read(&log).unwrap().starts_with(&before));
    assert_eq!(fs::read(tmp.path().join("counter")).unwrap(), b"xyz");
    assert_eq!(fs::read(&artifact).unwrap(), png());
    let requests = native.stop();
    assert_eq!(requests.len(), 3, "the destination tool runs once");
    let first = body(&requests[0]);
    let messages = first["messages"].as_array().unwrap();
    let calls = messages[1]["content"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    for (call, id) in calls.iter().zip(mapped) {
        assert_eq!(call["type"], "tool_use");
        assert_eq!(call["id"], id);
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
    assert!(first.to_string().contains("look at the source image"));
    assert!(first.to_string().contains("source answer"));
    assert!(first.to_string().contains("continue natively"));
    assert!(!first.to_string().contains("source-signature"));
    assert!(tool_result(&requests[1], "native-work").contains("native-result"));
    assert_prefix_stable("anthropic_messages", &requests);
    let after = records(&log);
    assert!(after.contains(media), "stored media metadata is unchanged");
    let uses: Vec<_> = after
        .iter()
        .filter_map(|r| r["message"]["tool_calls"].as_array())
        .flatten()
        .map(|call| call["id"].as_str().unwrap())
        .collect();
    let results: Vec<_> = after
        .iter()
        .filter_map(|r| r["message"]["tool_call_id"].as_str())
        .collect();
    assert_eq!(uses, [ids[0], ids[1], "native-work"]);
    assert_eq!(
        results, uses,
        "native-only ID mapping never rewrites the log"
    );
    let attempts: Vec<_> = after.iter().filter(|r| r["type"] == "attempt").collect();
    assert_eq!(attempts.len(), 5);
    for attempt in &attempts[2..] {
        assert_eq!(attempt["unsent_thinking"], 1, "{attempt}");
    }
}

#[test]
fn explicit_profile_media_preflight_refuses_before_any_log_write_or_request() {
    let mut view = call(0, "view", "cat shot.png");
    view["function"]["arguments"] = json!({"command":"cat shot.png","view":true})
        .to_string()
        .into();
    let (tmp, source) = fixture(
        vec![response(&chat(Some(json!([view])))), response(&chat(None))],
        json!({"media":["image/png"]}),
    );
    // Surplus replies let a broken preflight finish rather than hang; neither
    // destination request is permitted, and no response body belongs in a note.
    let native = Peer::start(vec![
        answer("anthropic_messages", "provider-body-sentinel"),
        answer("anthropic_messages", "provider-body-sentinel"),
    ]);
    let mut config: Value =
        serde_json::from_slice(&fs::read(tmp.path().join("config")).unwrap()).unwrap();
    config["default"] = json!("fixture");
    config["profiles"]["native"] = json!({"endpoint":native.url,"model":"native-fixture",
        "wire":"anthropic_messages","max_tokens":1024,"media":["image/jpeg"]});
    write(&tmp.path().join("config"), &config);
    fs::write(tmp.path().join("shot.png"), png()).unwrap();
    lh_testkit::succeeded(&run(tmp.path(), "retain this image"));
    assert_eq!(source.stop().len(), 2);
    let log = tmp.path().join("session/conversation.jsonl");
    let original = fs::read(&log).unwrap();
    let records = records(&log);
    let media = records
        .iter()
        .find(|r| r["message"]["files"].is_array())
        .unwrap();
    let hash = media["message"]["files"][0]["sha256"].as_str().unwrap();
    let artifact = tmp.path().join(format!("session/media-{hash}.png"));
    let mut outputs = Vec::new();
    for error in ["UnsupportedMedia", "MissingMedia"] {
        if error == "MissingMedia" {
            config["profiles"]["native"]["media"] = json!(["image/png"]);
            write(&tmp.path().join("config"), &config);
            fs::remove_file(&artifact).unwrap();
        }
        let output = lh_testkit::output(
            lh(tmp.path())
                .args(turn("config", "./session", "must not be appended"))
                .args(["--profile", "native"]),
        );
        let unchanged = fs::read(&log).unwrap() == original;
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
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(error), "{stderr}");
        assert!(!stderr.contains("profile native:"), "{stderr}");
        assert!(!stderr.contains("provider-body-sentinel"), "{stderr}");
        assert!(
            unchanged,
            "{error}: settings, frame and history must stay byte-exact"
        );
    }
    assert_eq!(fs::read(&log).unwrap(), original);
}

/// A view call that gives no file says why, and how stdout starts.
#[test]
fn a_view_call_without_a_file_says_why() {
    for wire in ["chat_completions", "openai_responses", "anthropic_messages"] {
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
        lh_testkit::succeeded(&run(tmp.path(), "look"));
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
    for wire in ["chat_completions", "openai_responses", "anthropic_messages"] {
        for mode in ["ask", "deny", "duplicate", "partial"] {
            let tmp = lh_testkit::tempdir();
            let mut calls = json!([
                call(0, "one", "sh -c 'printf unsafe > marker'"),
                call(1, "two", "sh -c 'printf unsafe > marker'")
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
            let mut config = json!({"version":1,"endpoint":peer.url,"model":"fixture","wire":wire,"allow_http":true});
            match mode {
                "ask" => {}
                "deny" => config["policy"] = json!({"shell": {"sh -c.*": "deny"}}),
                _ => config["policy"] = allow(),
            }
            configure(tmp.path(), config);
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
            let requests = peer.finish();
            let log = fs::read_to_string(tmp.path().join("session/conversation.jsonl")).unwrap();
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
                // Calls from a broken stream are never kept.
                assert!(!log.contains("tool_calls"));
            }
        }
    }
}
#[test]
fn calls_that_cannot_run_are_answered_and_the_turn_goes_on() {
    for wire in ["chat_completions", "openai_responses", "anthropic_messages"] {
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
        calls[4]["function"]["arguments"] = json!({"command":slow,"timeout":1}).to_string().into();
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
        let items = items(&requests[1]);
        // What each call's result says, and the arguments sent back.
        let result = |id: &str| {
            let item = items.iter().find(|i| {
                i["tool_call_id"] == id
                    || (i["type"] == "function_call_output" && i["call_id"] == id)
                    || (i["type"] == "tool_result" && i["tool_use_id"] == id)
            });
            let item = item.unwrap_or_else(|| panic!("{wire}: no result for {id}"));
            let text = item.get("content").or(item.get("output")).unwrap();
            text.as_str().unwrap().lines().next().unwrap().to_owned()
        };
        let sent: Vec<_> = match wire {
            "chat_completions" => {
                let reply = items.iter().find(|i| i["tool_calls"].is_array()).unwrap();
                let calls = reply["tool_calls"].as_array().unwrap();
                calls
                    .iter()
                    .map(|c| c["function"]["arguments"].clone())
                    .collect()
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
            r#"not run: unknown argument "dir"; the arguments are ["command", "timeout", "input", "output"]"#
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
fn named_outputs_feed_later_calls_and_outlive_the_run() {
    let shell = |index, id: &str, arguments: Value| {
        let arguments = arguments.to_string();
        json!({"index":index,"id":id,"type":"function","function":{"name":"shell","arguments":arguments}})
    };
    let first = json!([
        shell(
            0,
            "save",
            json!({"command":"sh -c 'echo b; echo a'","output":"list"})
        ),
        shell(1, "read", json!({"command":"cat","input":"list"})),
        shell(2, "missing", json!({"command":"cat","input":"nope"})),
        // A call that does not run still takes the name.
        shell(
            3,
            "invalid",
            json!({"command":"true","output":"list","timeout":0})
        ),
        shell(4, "gone", json!({"command":"cat","input":"list"})),
        shell(5, "number", json!({"command":"cat","input":"0"})),
        shell(6, "digits", json!({"command":"true","output":"12"})),
        shell(7, "kept", json!({"command":"printf kept","output":"kept"})),
    ]);
    let second = json!([shell(0, "resumed", json!({"command":"cat","input":"kept"}))]);
    let (tmp, peer) = fixture(
        vec![
            response(&chat(Some(first))),
            response(&chat(None)),
            response(&chat(Some(second))),
            response(&chat(None)),
        ],
        json!({}),
    );
    lh_testkit::succeeded(&run(tmp.path(), "first"));
    lh_testkit::succeeded(&run(tmp.path(), "second"));
    let requests = peer.finish();
    let result = |request: usize, id: &str| {
        let body = body(&requests[request]);
        let messages = body["messages"].as_array().unwrap().clone();
        let found = messages.into_iter().find(|m| m["tool_call_id"] == id);
        found.unwrap()["content"].as_str().unwrap().to_owned()
    };
    assert_eq!(
        result(1, "save"),
        "exit 0\noutput saved as \"list\": 4 bytes, 2 lines"
    );
    assert_eq!(result(1, "read"), "exit 0\n\nb\na\n");
    assert_eq!(
        result(1, "missing"),
        r#"not run: no output is named "nope""#
    );
    assert!(result(1, "invalid").starts_with("not run: timeout"));
    assert_eq!(result(1, "gone"), r#"not run: no output is named "list""#);
    assert_eq!(result(1, "number"), "exit 0\n\nb\na\n");
    assert_eq!(
        result(1, "digits"),
        r#"not run: output must not be only digits: numbers already name outputs, not "12""#
    );
    assert_eq!(result(3, "resumed"), "exit 0\n\nkept");
}
#[test]
fn a_rule_sees_stdin_as_a_redirect() {
    let shell = |index, id: &str, arguments: Value| {
        let arguments = arguments.to_string();
        json!({"index":index,"id":id,"type":"function","function":{"name":"shell","arguments":arguments}})
    };
    let calls = json!([
        shell(0, "save", json!({"command":"printf x","output":"list"})),
        shell(1, "plain", json!({"command":"cat"})),
        shell(2, "fed", json!({"command":"cat","input":"list"})),
    ]);
    let safe = "(printf|cat)( [^;&|<>$`()\\n]*)?";
    let (tmp, peer) = fixture(
        vec![response(&chat(Some(calls))), response(&chat(None))],
        json!({"policy":{"shell":{safe:"allow", "cat < \"list\"":"deny"}}}),
    );
    lh_testkit::succeeded(&run(tmp.path(), "go"));
    peer.finish();
    let policies: Vec<_> = (lh_testkit::records(&tmp.path().join("session/conversation.jsonl")))
        .into_iter()
        .filter(|record| record["type"] == "policy")
        .map(|record| record["decision"].clone())
        .collect();
    assert_eq!(policies, [json!("allow"), json!("allow"), json!("deny")]);
}
#[test]
fn the_tool_schema_asks_for_no_caption() {
    let (tmp, peer) = fixture(
        vec![
            response(&stream(
                "chat_completions",
                Some(json!([call(0, "call-1", "printf literal-token")])),
            )),
            response(&stream("chat_completions", None)),
        ],
        json!({}),
    );
    let output = run_in(tmp.path());
    lh_testkit::succeeded(&output);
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
    let tmp = lh_testkit::tempdir();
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
        [&json!("done"), &Value::Null, &json!("InvalidYaml")]
    );
    // The facts that locate it: the parser's reason, the file, the line.
    let detail = done["detail"].as_str().unwrap();
    assert!(
        detail.starts_with("InvalidYaml: unknown field `unknown`"),
        "{detail}"
    );
    assert!(
        detail.contains(" · path ~/config · line 1, column "),
        "{detail}"
    );
    assert!(
        done["at"]
            .as_str()
            .unwrap()
            .starts_with("crates/lh-config/src/"),
        "{done}"
    );
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(
        stderr.starts_with("lh: InvalidYaml: unknown field `unknown`"),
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
        lh_testkit::output(lh(tmp.path()).args(["--help", "--json"]))
            .status
            .code(),
        Some(2)
    );
    assert!(
        lh_testkit::output(lh(tmp.path()).arg("--help"))
            .status
            .success()
    );
}
#[test]
fn a_program_rule_decides_each_call_and_its_reason_reaches_the_model() {
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(vec![
        response(&chat(Some(json!([
            call(0, "one", "printf ok"),
            call(1, "two", "rm -rf x"),
        ])))),
        response(&chat(None)),
    ]);
    // The program reads the call as JSON on stdin and answers by its exit.
    // It sees no key, whatever holds it.
    let judge = tmp.path().join("judge");
    let script = r#"#!/bin/sh
input=$(cat)
[ -z "$FIXTURE_API_KEY$KEY_HOLDER" ] || exit 1
case $input in *'"profile":"fixture"'*) ;; *) exit 1;; esac
case $input in *'"text":"rm '*) echo '  no removing here  ' >&2; exit 2;; esac
case $input in *'"text":"touch '*) exit 1;; esac
exit 0
"#;
    fs::write(&judge, script).unwrap();
    fs::set_permissions(&judge, fs::Permissions::from_mode(0o755)).unwrap();
    let setup = |url: &str| {
        configure(
            tmp.path(),
            json!({"version":1,"endpoint":url,"model":"fixture","allow_http":true,
                "api_key_command":"printf synthetic-held",
                "policy":{"shell":{"(?s).*":["./judge"]}}}),
        )
    };
    // `--json` last: text mode leaves it off.
    let turn = |session, json: bool| {
        let args = turn("config", session, "fixture");
        lh_testkit::output(
            lh(tmp.path())
                .env("FIXTURE_API_KEY", "synthetic-named")
                .env("KEY_HOLDER", "synthetic-held")
                .args(&args[..args.len() - usize::from(!json)]),
        )
    };
    setup(&peer.url);
    let output = turn("./session", true);
    lh_testkit::succeeded(&output);
    let requests = peer.finish();
    assert!(tool_result(&requests[1], "one").starts_with("exit 0\n"));
    let denied = tool_result(&requests[1], "two");
    assert!(
        denied.starts_with("not run: denied by policy: no removing here\n"),
        "{denied}"
    );
    let policies: Vec<_> = (lh_testkit::records(&tmp.path().join("session/conversation.jsonl")))
        .into_iter()
        .filter(|record| record["type"] == "policy")
        .map(|record| (record["decision"].clone(), record["rule"].clone()))
        .collect();
    assert_eq!(
        policies,
        [(json!("allow"), json!(1)), (json!("deny"), json!(1))]
    );
    // A program that answers ask stops a turn with no one to ask.
    let peer = Peer::start(vec![response(&chat(Some(json!([call(
        0,
        "three",
        "touch ran"
    )]))))]);
    setup(&peer.url);
    // Text mode, as a script runs it: what the caller must act on is stderr.
    let output = turn("./again", false);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    peer.finish();
    assert!(!tmp.path().join("ran").exists());
    // stderr names the rule that asked, as `lh policy check` does.
    let stderr = String::from_utf8_lossy(&output.stderr);
    let asked: Vec<Value> = (stderr.lines())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["type"] == "policy")
        .collect();
    assert_eq!(asked.len(), 1, "{stderr}");
    let why = asked[0]["why"].as_str().unwrap();
    assert!(
        why.starts_with(r#"shell rule 1 "(?s).*": program"#),
        "{why}"
    );
    let last = (lh_testkit::records(&tmp.path().join("again/conversation.jsonl")))
        .into_iter()
        .filter(|record| record["type"] == "policy")
        .map(|record| (record["decision"].clone(), record["rule"].clone()))
        .next_back();
    assert_eq!(last, Some((json!("ask"), json!(1))));
}
/// `--auto` allows what the configured policy denies, and its record names no
/// rule, so a log tells the bypass from a rule that decided.
#[test]
fn auto_allows_what_policy_denies_and_its_record_names_no_rule() {
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(vec![
        response(&chat(Some(json!([call(0, "ran", "touch made")])))),
        response(&chat(None)),
    ]);
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":&peer.url,"model":"fixture","allow_http":true,
            "policy":{"shell":{"touch .*":"deny"}}}),
    );
    let output = lh_testkit::output(
        lh(tmp.path())
            .args(turn("config", "./auto", "go"))
            .arg("--auto"),
    );
    lh_testkit::succeeded(&output);
    let requests = peer.finish();
    assert_eq!(tool_result(&requests[1], "ran"), "exit 0");
    assert!(tmp.path().join("made").exists());
    let last = (lh_testkit::records(&tmp.path().join("auto/conversation.jsonl")))
        .into_iter()
        .rfind(|record| record["type"] == "policy")
        .unwrap();
    assert_eq!(last["decision"], json!("allow"), "{last}");
    assert!(last.get("rule").is_none(), "{last}");
}
/// A launcher belongs to a profile: a file-level one is refused, naming the
/// field and the file, in `lh run` and in a command that only reads the file.
#[test]
fn a_file_level_launcher_is_refused_by_every_load_path() {
    let tmp = lh_testkit::tempdir();
    // Written as text: the fixtures' helper would move it into the profile.
    fs::write(
        tmp.path().join("config"),
        r#"{"default": "fixture", "allow_http": true, "environment": ["/bin/sh", "-c"],
            "policy": {"shell": "allow"},
            "profiles": {"fixture": {"endpoint": "http://127.0.0.1:1", "model": "fixture"}}}"#,
    )
    .unwrap();
    for args in [
        &[
            "run",
            "--config",
            "config",
            "--session",
            "./s",
            "--prompt",
            "one",
        ][..],
        &["policy", "check", "--config", "config", "shell", "pwd"][..],
    ] {
        let output = lh_testkit::output(lh(tmp.path()).args(args));
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.starts_with("lh: InvalidConfig\n"), "{stderr}");
        assert!(
            stderr.contains("\n  in: field `environment` of ~/config\n"),
            "{stderr}"
        );
    }
    // A refused configuration starts nothing.
    assert!(!tmp.path().join("s").exists());
}

#[test]
fn policy_check_names_the_rule_that_decides() {
    let tmp = lh_testkit::tempdir();
    // As text: rules apply in the file's order, which a JSON map would sort.
    let config = r#"{"default": "a", "allow_http": true,
        "profiles": {
            "a": {"endpoint": "http://127.0.0.1:9", "model": "fixture"},
            "b": {"endpoint": "http://127.0.0.1:9", "model": "fixture", "policy": {"shell": "allow"}}
        },
        "policy": {
            "shell": {
                "git.*": "ask",
                "(pwd|git status)( [^;&|<>$`()\\n]*)?": "allow",
                "git push.*": "deny",
                "make( .*)?": ["./judge", "--strict"]
            },
            "mcp": {"files (read|list)": "allow"}
        }}"#;
    fs::write(tmp.path().join("config"), config).unwrap();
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
        let output = lh_testkit::output(
            lh(tmp.path())
                .args(["policy", "check", "--config", "config"])
                .args([tool, text]),
        );
        assert_eq!(output.status.code(), Some(exit), "{text:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let mut expected = json!({"version":1,"type":"policy","source":"config",
            "profile":"a","tool":tool,"decision":decision});
        if let Some((number, regex)) = rule {
            expected["rule"] = json!(number);
            expected["regex"] = json!(regex);
        }
        assert_eq!(report, expected, "{text:?}");
    }
    // A program rule decides only in a turn; its path is the config's.
    let check = |args: &[&str]| {
        let output = lh_testkit::output(
            lh(tmp.path())
                .args(["policy", "check", "--config", "config"])
                .args(args),
        );
        let report = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
        (output, report)
    };
    let (output, report) = check(&["shell", "make test"]);
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        (&report["decision"], &report["rule"]),
        (&json!("program"), &json!(4))
    );
    let judge = tmp.path().join("judge");
    assert_eq!(report["program"], json!([judge, "--strict"]));
    // A profile's policy replaces the file's whole: one action for every call.
    let (output, report) = check(&["--profile", "b", "shell", "git push"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        report,
        json!({"version":1,"type":"policy","source":"config","profile":"b",
            "tool":"shell","decision":"allow","rule":1})
    );
    let (_, report) = check(&["--profile", "b", "mcp", "files read"]);
    assert_eq!(report["decision"], "ask");
    // An `agent` call's text is the child's profile; no rule here asks.
    let (_, report) = check(&["agent", "b"]);
    assert_eq!(
        (report["tool"].as_str(), report["decision"].as_str()),
        (Some("agent"), Some("ask"))
    );
    // A tool lh does not have fails by name.
    let (output, _) = check(&["browser", "a"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("UnknownTool") && stderr.contains("shell, mcp, agent"),
        "{stderr}"
    );
}

#[test]
fn command_environment_excludes_selected_and_known_secrets() {
    // `BASH_ENV` is bash's startup file, so only bash shows that lh clears
    // it: a machine without bash has nothing here to check.
    let Some(bash) = lh_testkit::bash() else {
        eprintln!("skipped: bash not on PATH");
        return;
    };
    let bash = bash.to_str().unwrap();
    let tmp = lh_testkit::tempdir();
    let shell = r#"sh -c 'printf "%s|%s|%s|%s|%s|%s|%s" "$FIXTURE_KEY" "$KEY_COPY" "$OPENAI_API_KEY" "$BASH_ENV" "$HTTPS_PROXY" "$LH_SESSION_DIR" "$LH_CONFIG"'"#;
    let peer = Peer::start(vec![
        response(&chat(Some(json!([call(0, "one", shell)])))),
        response(&chat(None)),
    ]);
    // The config lives in its own directory, so where the key command runs is
    // told apart from where lh runs and its commands follow.
    let conf = tmp.path().join("conf");
    fs::create_dir(&conf).unwrap();
    configure(
        &conf,
        json!({"version":1,"endpoint":peer.url,"model":"fixture","allow_http":true,
            "api_key_command":"pwd > key-cwd; printenv FIXTURE_KEY","policy":allow(),
            "environment":[bash, "-c"]}),
    );
    // A startup file that prints would corrupt the key, so no shell reads one.
    fs::write(tmp.path().join("noise"), "echo noise").unwrap();
    let result = lh_testkit::output(
        lh(tmp.path())
            .env("FIXTURE_KEY", "synthetic-selected")
            .env("KEY_COPY", "synthetic-selected")
            .env("OPENAI_API_KEY", "synthetic-known")
            .env("BASH_ENV", tmp.path().join("noise"))
            .env("ENV", tmp.path().join("noise"))
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("LH_SESSION_DIR", "/tmp/hijack")
            .env("LH_CONFIG", "/tmp/hijack")
            .args(turn("conf/config", "./session", "fixture")),
    );
    assert_eq!(result.status.code(), Some(0));
    // lh sets neither its config nor its session directory.
    assert_eq!(
        fs::read(tmp.path().join("session/tool-0.bin")).unwrap(),
        b"||||||"
    );
    // The key command runs in the config's directory, never where lh runs.
    assert!(conf.join("key-cwd").is_file());
    assert!(!tmp.path().join("key-cwd").exists());
    let log = fs::read_to_string(tmp.path().join("session/conversation.jsonl")).unwrap();
    assert!(!log.contains("synthetic-selected") && !log.contains("synthetic-known"));
    assert!(peer.finish()[0].head.contains("Bearer synthetic-selected"));
}

#[test]
fn the_environment_runs_commands_and_the_key_command_stays_local() {
    // `echo` is no shell: it says the text back, unparsed. It is named
    // without a path, as the environment's program is: PATH finds it.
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
        let tmp = lh_testkit::tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(json!([call(0, "one", command)])))),
            response(&chat(None)),
        ]);
        configure(
            tmp.path(),
            json!({"version":1,"endpoint":peer.url,"model":"fixture","allow_http":true,
                "api_key_command":"printf synthetic-local","policy":{"shell":"allow"},"environment":argv}),
        );
        let result = run(tmp.path(), "fixture");
        assert_eq!(result.status.code(), Some(0), "{argv}");
        let requests = peer.finish();
        // Through the environment, the key command would print its own text.
        assert!(
            requests[0].head.contains("Bearer synthetic-local"),
            "{argv}"
        );
        let said = tool_result(&requests[1], "one");
        assert!(said.starts_with(expected), "{argv}: {said}");
    }
}
/// The launcher probes print their identity, directory, fixed argument and literal
/// command instead of executing model text. Only the named POSIX shell runs.
fn probe_environment(name: &str) -> Value {
    json!([
        "/bin/sh",
        "-c",
        "printf '%s|' \"$0\"; pwd; printf '[%s]' \"$@\"",
        name,
        "fixed arg"
    ])
}
fn probe_output(name: &str, cwd: &Path, command: &str) -> String {
    format!("{name}|{}\n[fixed arg][{command}]", cwd.display())
}
/// A real executable that delegates to the POSIX shell. A symlink to a shell
/// that dispatches on its own name (busybox) fails when the name changes.
fn shell_launcher(path: &Path) {
    fs::write(path, "#!/bin/sh\nexec /bin/sh \"$@\"\n").unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}
fn has_probe_shell() -> bool {
    let found = Path::new("/bin/sh").is_file();
    if !found {
        eprintln!("skipped: /bin/sh is unavailable");
    }
    found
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

fn assert_no_damaged_copy(session: &Path) {
    assert!(fs::read_dir(session).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("damaged-")
    }));
}

#[test]
fn a_new_session_records_its_resolved_environment() {
    if !has_probe_shell() {
        return;
    }
    let tmp = lh_testkit::tempdir();
    for dir in ["settings", "bin"] {
        fs::create_dir(tmp.path().join(dir)).unwrap();
    }
    shell_launcher(&tmp.path().join("bin/launcher"));
    // A command inherits lh's own directory; the process prints it.
    let here = tmp.path().canonicalize().unwrap();
    let peer = Peer::start(vec![
        response(&chat(Some(json!([call(0, "probe", "literal; $HOME")])))),
        response(&chat(None)),
    ]);
    let mut environment = probe_environment("relative");
    environment[0] = json!("../bin/../bin/launcher");
    configure(
        &tmp.path().join("settings"),
        json!({"endpoint":peer.url,"model":"fixture","allow_http":true,
            "api_key_command":"printf synthetic-key","policy":{"shell":"allow"},
            "environment":environment}),
    );
    lh_testkit::succeeded(&lh_testkit::output(lh(tmp.path()).args(turn(
        "settings/config",
        "./session",
        "inspect the launcher",
    ))));
    let log = records(&tmp.path().join("session/conversation.jsonl"));
    environment[0] = json!(tmp.path().join("bin/launcher"));
    assert_eq!(log[0]["version"], 13);
    assert_eq!(log[0]["environment"], environment);
    assert!(log[0].get("cwd").is_none(), "a session names no directory");
    assert!(log[0]["created_ms"].is_u64());
    let expected = probe_output("relative", &here, "literal; $HOME");
    assert_eq!(
        fs::read(tmp.path().join("session/tool-0.bin")).unwrap(),
        expected.as_bytes()
    );
    let requests = peer.stop();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].head.contains("Bearer synthetic-key"));
    assert_eq!(
        tool_result(&requests[1], "probe"),
        format!("exit 0\n\n{expected}")
    );
    assert_prefix_stable("chat_completions", &requests);
}

#[test]
fn a_bare_saved_environment_program_is_looked_up_on_path_each_turn() {
    if !has_probe_shell() {
        return;
    }
    let mut environment = probe_environment("bare");
    environment[0] = json!("fixture-launcher");
    let (tmp, peer) = fixture(
        vec![
            response(&chat(Some(json!([call(0, "first", "probe")])))),
            response(&chat(None)),
            response(&chat(Some(json!([call(0, "second", "probe")])))),
            response(&chat(None)),
        ],
        json!({"environment":environment,"policy":{"shell":"allow"},
            "api_key_command":"printf synthetic-key"}),
    );
    for dir in ["first-bin", "second-bin"] {
        fs::create_dir(tmp.path().join(dir)).unwrap();
        shell_launcher(&tmp.path().join(dir).join("fixture-launcher"));
    }
    let launch = |bin: &str, prompt: &str| {
        lh_testkit::output(lh(tmp.path()).env("PATH", tmp.path().join(bin)).args(turn(
            "config",
            "./session",
            prompt,
        )))
    };
    lh_testkit::succeeded(&launch("first-bin", "first"));
    let path = tmp.path().join("session/conversation.jsonl");
    let before = fs::read(&path).unwrap();
    assert_eq!(records(&path)[0]["environment"], environment);
    // The first lookup result is gone. A saved absolute executable would
    // fail now, whereas the saved bare name resolves in this run's PATH.
    fs::remove_file(tmp.path().join("first-bin/fixture-launcher")).unwrap();
    lh_testkit::succeeded(&launch("second-bin", "second"));
    assert!(fs::read(&path).unwrap().starts_with(&before));
    let requests = peer.stop();
    assert_eq!(requests.len(), 4);
    let expected = probe_output("bare", &tmp.path().canonicalize().unwrap(), "probe");
    for (request, id) in [(&requests[1], "first"), (&requests[3], "second")] {
        assert_eq!(tool_result(request, id), format!("exit 0\n\n{expected}"));
        assert!(request.head.contains("Bearer synthetic-key"));
    }
    assert_prefix_stable("chat_completions", &requests);
}

#[test]
fn config_and_profile_changes_never_replace_a_saved_environment() {
    if !has_probe_shell() {
        return;
    }
    let original = probe_environment("saved");
    let (tmp, peer) = fixture(
        ["first", "config", "profile"]
            .into_iter()
            .flat_map(|id| {
                [
                    response(&chat(Some(json!([call(0, id, "probe")])))),
                    response(&chat(None)),
                ]
            })
            .collect(),
        json!({"environment":original,"policy":{"shell":"allow"},
            "api_key_command":"printf synthetic-key"}),
    );
    lh_testkit::succeeded(&run(tmp.path(), "first"));
    let path = tmp.path().join("session/conversation.jsonl");
    let before = fs::read(&path).unwrap();
    let header = records(&path)[0].clone();
    let config_path = tmp.path().join("config");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["profiles"]["fixture"]["environment"] = probe_environment("changed-config");
    write(&config_path, &config);
    lh_testkit::succeeded(&run(tmp.path(), "config changed"));
    config["default"] = json!("fixture");
    config["profiles"]["replacement"] = config["profiles"]["fixture"].clone();
    config["profiles"]["replacement"]["environment"] = probe_environment("changed-profile");
    write(&config_path, config);
    lh_testkit::succeeded(&lh_testkit::output(
        lh(tmp.path())
            .args(turn("config", "./session", "profile changed"))
            .args(["--profile", "replacement"]),
    ));
    assert!(fs::read(&path).unwrap().starts_with(&before));
    let log = records(&path);
    assert_eq!(log[0], header);
    assert_eq!(log[0]["environment"], original);
    assert_eq!(log.iter().filter(|r| r["type"] == "frame").count(), 1);
    assert_eq!(
        log.iter().rev().find(|r| r["type"] == "settings").unwrap()["profile"],
        "replacement"
    );
    let requests = peer.stop();
    assert_eq!(requests.len(), 6);
    let expected = probe_output("saved", &tmp.path().canonicalize().unwrap(), "probe");
    for (request, id) in [
        (&requests[1], "first"),
        (&requests[3], "config"),
        (&requests[5], "profile"),
    ] {
        assert_eq!(tool_result(request, id), format!("exit 0\n\n{expected}"));
    }
    assert_prefix_stable("chat_completions", &requests);
}

#[test]
fn a_saved_environment_controls_dash_validation_after_config_changes() {
    if !has_probe_shell() {
        return;
    }
    for allowed in [false, true] {
        let mut saved = probe_environment("saved-dash");
        if allowed {
            saved.as_array_mut().unwrap().push(json!("--"));
        }
        let (tmp, peer) = fixture(
            vec![
                response(&chat(Some(json!([call(0, "first", "probe")])))),
                response(&chat(None)),
                response(&chat(Some(json!([call(0, "dash", "-n x")])))),
                response(&chat(None)),
            ],
            json!({"environment":saved,"policy":{"shell":"allow"},
                "api_key_command":"printf synthetic-key"}),
        );
        lh_testkit::succeeded(&run(tmp.path(), "create"));
        let path = tmp.path().join("session/conversation.jsonl");
        let before = fs::read(&path).unwrap();
        let config_path = tmp.path().join("config");
        let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        let mut changed = probe_environment("changed-dash");
        if !allowed {
            changed.as_array_mut().unwrap().push(json!("--"));
        }
        config["profiles"]["fixture"]["environment"] = changed;
        write(&config_path, config);
        lh_testkit::succeeded(&run(tmp.path(), "dash after config edit"));
        assert!(fs::read(&path).unwrap().starts_with(&before));
        assert_eq!(records(&path)[0]["environment"], saved);
        let requests = peer.stop();
        assert_eq!(requests.len(), 4);
        let result = tool_result(&requests[3], "dash");
        if allowed {
            let expected = format!(
                "exit 0\n\nsaved-dash|{}\n[fixed arg][--][-n x]",
                tmp.path().canonicalize().unwrap().display()
            );
            assert_eq!(result, expected);
        } else {
            assert!(
                result.starts_with("not run: a command must not start with \"-\""),
                "{result}"
            );
        }
        assert_prefix_stable("chat_completions", &requests);
    }
}

#[test]
fn an_idle_source_header_edit_changes_the_next_turn_environment() {
    if !has_probe_shell() {
        return;
    }
    let (tmp, peer) = fixture(
        vec![
            response(&chat(Some(json!([call(0, "before", "probe")])))),
            response(&chat(None)),
            response(&chat(Some(json!([call(0, "after", "probe")])))),
            response(&chat(None)),
        ],
        json!({"environment":probe_environment("configured"),
            "policy":{"shell":"allow"},"api_key_command":"printf synthetic-key"}),
    );
    lh_testkit::succeeded(&run(tmp.path(), "first"));
    let path = tmp.path().join("session/conversation.jsonl");
    let before = fs::read(&path).unwrap();
    let original_header = records(&path)[0].clone();
    let edited = edited_session_header(&before, |header| {
        header["environment"] = probe_environment("owner-edited");
    });
    fs::write(&path, &edited).unwrap();
    lh_testkit::succeeded(&run(tmp.path(), "after the idle source edit"));
    assert!(fs::read(&path).unwrap().starts_with(&edited));
    let header = &records(&path)[0];
    assert_eq!(header["environment"], probe_environment("owner-edited"));
    assert_eq!(header["created_ms"], original_header["created_ms"]);
    let requests = peer.stop();
    assert_eq!(requests.len(), 4);
    let here = tmp.path().canonicalize().unwrap();
    for (index, id, name) in [(1, "before", "configured"), (3, "after", "owner-edited")] {
        let expected = probe_output(name, &here, "probe");
        assert_eq!(
            tool_result(&requests[index], id),
            format!("exit 0\n\n{expected}")
        );
    }
    assert_prefix_stable("chat_completions", &requests);
}

#[test]
fn invalid_saved_environments_refuse_without_changing_session_bytes() {
    if !has_probe_shell() {
        return;
    }
    let (tmp, peer) = fixture(
        vec![response(&chat(None)); 4],
        json!({"api_key_command":"printf synthetic-key"}),
    );
    lh_testkit::succeeded(&run(tmp.path(), "create"));
    let session = tmp.path().join("session");
    let path = session.join("conversation.jsonl");
    let original = fs::read(&path).unwrap();
    for (name, environment, error) in [
        ("missing", None, "InvalidJson"),
        ("empty", Some(json!([])), "InvalidJson"),
        (
            "relative",
            Some(json!(["./launcher", "arg"])),
            "InvalidArgv",
        ),
    ] {
        let changed = edited_session_header(&original, |header| {
            let object = header.as_object_mut().unwrap();
            object.remove("environment");
            if let Some(environment) = environment {
                object.insert("environment".into(), environment);
            }
        });
        fs::write(&path, &changed).unwrap();
        let output = run(tmp.path(), "must not start");
        assert_eq!(output.status.code(), Some(1), "{name}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(error), "{name}: {stderr}");
        assert_eq!(fs::read(&path).unwrap(), changed, "{name}");
        assert_no_damaged_copy(&session);
    }
    assert_eq!(
        peer.stop().len(),
        1,
        "invalid headers never reach the provider"
    );
}

#[test]
fn a_version_nine_session_with_a_torn_tail_is_not_repaired_or_started() {
    if !has_probe_shell() {
        return;
    }
    let (tmp, peer) = fixture(
        vec![response(&chat(None)); 2],
        json!({"api_key_command":"printf synthetic-key"}),
    );
    lh_testkit::succeeded(&run(tmp.path(), "create"));
    let session = tmp.path().join("session");
    let path = session.join("conversation.jsonl");
    let original = fs::read(&path).unwrap();
    let mut legacy = edited_session_header(&original, |header| {
        header["version"] = json!(9);
        header.as_object_mut().unwrap().remove("environment");
    });
    legacy.extend_from_slice(b"{\"type\":\"message\"");
    fs::write(&path, &legacy).unwrap();
    let output = run(tmp.path(), "must not repair or start");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let current = format!("expected: {}", ::lh_host::session::VERSION);
    for expected in ["UnsupportedVersion", "found: 9", &current] {
        assert!(stderr.contains(expected), "{stderr}");
    }
    assert_eq!(fs::read(&path).unwrap(), legacy);
    assert_no_damaged_copy(&session);
    assert_eq!(
        peer.stop().len(),
        1,
        "legacy sessions never reach the provider"
    );
}

#[test]
fn the_default_environment_rejects_a_leading_dash() {
    // No `environment` is set, so the default bash runs commands; a dash
    // would make it read the command as one of its own options.
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(vec![
        response(&chat(Some(json!([call(0, "one", "-n x")])))),
        response(&chat(None)),
    ]);
    write(
        &tmp.path().join("config"),
        lh_testkit::config(json!({"version":1,"endpoint":peer.url,"model":"fixture",
            "allow_http":true,"api_key_command":"printf synthetic-local",
            "policy":{"shell":"allow"}})),
    );
    let result = run(tmp.path(), "fixture");
    assert_eq!(result.status.code(), Some(0));
    let said = tool_result(&peer.finish()[1], "one");
    assert!(
        said.starts_with("not run: a command must not start with \"-\""),
        "{said}"
    );
}
#[test]
fn the_shipped_default_environment_is_bash() {
    // No `environment` is set, so the shipped default runs the command, and
    // only bash sets `BASH_VERSION`: another shell prints the empty line.
    if lh_testkit::bash().is_none() {
        eprintln!("skipped: bash not on PATH, so the default cannot run");
        return;
    }
    let command = r#"echo "${BASH_VERSION:+bash}""#;
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(vec![
        response(&chat(Some(json!([call(0, "one", command)])))),
        response(&chat(None)),
    ]);
    write(
        &tmp.path().join("config"),
        lh_testkit::config(json!({"version":1,"endpoint":peer.url,"model":"fixture",
            "allow_http":true,"api_key_command":"printf synthetic-local",
            "policy":{"shell":"allow"}})),
    );
    let result = run(tmp.path(), "fixture");
    assert_eq!(result.status.code(), Some(0));
    let said = tool_result(&peer.finish()[1], "one");
    assert_eq!(said, "exit 0\n\nbash\n");
}
#[test]
fn an_old_or_empty_environment_fails_to_load() {
    let tmp = lh_testkit::tempdir();
    let base = json!({"version":1,"endpoint":"http://127.0.0.1:1","model":"fixture"});
    for (field, value, expected) in [
        (
            "shell",
            json!("/bin/sh"),
            "lh: InvalidYaml: unknown field `shell`",
        ),
        (
            "environment",
            json!([]),
            "lh: InvalidYaml: profiles.fixture: InvalidArgv",
        ),
    ] {
        let mut config = base.clone();
        config[field] = value;
        configure(tmp.path(), config);
        let result = run(tmp.path(), "x");
        assert_eq!(result.status.code(), Some(1), "{field}");
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert!(stderr.starts_with(expected), "{stderr}");
        assert!(!tmp.path().join("session").exists());
    }
}
#[test]
fn proxy_variables_count_only_with_proxy_env() {
    // Ignored by default: this proxy port is closed.
    let (tmp, peer) = fixture(vec![response(&chat(None))], json!({}));
    let direct = lh_testkit::output(
        lh(tmp.path())
            .env("http_proxy", "http://127.0.0.1:9")
            .args(turn("config", "./session", "fixture")),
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
    let proxied = lh_testkit::output(
        lh(tmp.path())
            .env("http_proxy", &proxy.url)
            .env("no_proxy", "")
            .args(turn("config", "./session", "fixture")),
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
    use std::{io::Read, process::Stdio, thread};
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(vec![
        response(&chat(Some(json!([
            call(
                0,
                "one",
                "sh -c 'printf x >> counter; printf ready > ready; while :; do :; done'"
            ),
            call(1, "two", "sh -c 'printf unsafe > marker'")
        ])))),
        response(&chat(None)),
    ]);
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture","allow_http":true,"policy":allow()}),
    );
    let mut child = lh(tmp.path())
        .args(turn("config", "./session", "fixture"))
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
    let ready = lh_testkit::until(|| tmp.path().join("ready").exists());
    let competing = run_in(tmp.path());
    assert_eq!(competing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&competing.stderr).contains("SessionBusy"));
    // SAFETY: child has not been reaped; signal only this exact owned fixture PID.
    let signaled = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(signaled, 0);
    // Startup and the competing-writer probe must not consume the cleanup budget.
    let code = exited(&mut child);
    lh_testkit::joined(reader);
    assert!(ready, "fixture command never started");
    assert_eq!(code, Some(130));
    assert!(!tmp.path().join("marker").exists());
    let log = fs::read_to_string(tmp.path().join("session/conversation.jsonl")).unwrap();
    assert!(log.contains(r#""status":"cancelled""#));
    assert!(log.contains(r#""reason":"not_run""#));
    assert!(logged(tmp.path()).contains("Cancelled"));
    let continued = run_in(tmp.path());
    lh_testkit::succeeded(&continued);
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
    let tmp = lh_testkit::tempdir();
    let mut child = lh(tmp.path())
        .arg("--help")
        .stdout(Stdio::from(writer))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    assert!(!child.wait().unwrap().success());
}

/// These cancellation fixtures own a CLI child and its isolated authority.
/// Reap the child on every path; a panic must not leave accepted work behind.
struct RunningScript {
    child: std::process::Child,
    root: std::path::PathBuf,
}
impl Drop for RunningScript {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            crate::phone::stop(&self.root);
        }
    }
}

#[test]
fn unread_stdout_pipe_does_not_prevent_cancellation() {
    use std::{
        io::{ErrorKind, Read, Write},
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
        process::Stdio,
        sync::mpsc,
    };
    let tmp = lh_testkit::tempdir();
    let (flooded, flooding) = mpsc::channel();
    // Keep an extra request slot: cancellation must not retry or duplicate
    // the inference. The clone keeps the first response open in this thread.
    let peer = Peer::serve(2, move |index, socket| {
        assert_eq!(index, 0, "cancellation started another provider request");
        let chunk = json!({"choices":[{"index":0,"delta":{"content":"x".repeat(64*1024)},"finish_reason":null}]});
        let body = events(&vec![chunk; 8]);
        // No finish reason, [DONE], or complete HTTP body: accepted work
        // cannot legitimately finish before the explicit cancellation.
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len() + 1
        );
        socket.write_all(head.as_bytes()).unwrap();
        socket.write_all(body.as_bytes()).unwrap();
        flooded.send(socket.try_clone().unwrap()).unwrap();
    });
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture","allow_http":true}),
    );
    let mut descriptors = [-1; 2];
    // SAFETY: pipe initializes two descriptor slots on success.
    assert_eq!(unsafe { libc::pipe(descriptors.as_mut_ptr()) }, 0);
    // SAFETY: successful pipe returned two new, separately owned descriptors.
    let (reader, writer) = unsafe {
        (
            OwnedFd::from_raw_fd(descriptors[0]),
            OwnedFd::from_raw_fd(descriptors[1]),
        )
    };
    for descriptor in [&reader, &writer] {
        // SAFETY: each descriptor is owned above. Only the child's explicitly
        // duplicated stdout may survive exec, not these fixture copies.
        let protected =
            unsafe { libc::fcntl(descriptor.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        assert_eq!(protected, 0);
    }
    let mut child = RunningScript {
        child: lh(tmp.path())
            .args(turn("config", "./session", "fixture"))
            .stdout(Stdio::from(writer.try_clone().unwrap()))
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
        root: tmp.path().into(),
    };
    let mut socket = flooding.recv_timeout(lh_testkit::HANG).unwrap();
    socket.set_nonblocking(true).unwrap();
    // The complete request and the flood were observed by the provider.
    // Never read stdout: poll its spare writer until the pipe really exerts
    // backpressure, without guessing its capacity or sleeping for readiness.
    let mut writable = libc::pollfd {
        fd: writer.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    assert!(
        lh_testkit::until(|| {
            assert!(
                child.child.try_wait().unwrap().is_none(),
                "script exited before cancellation"
            );
            // SAFETY: one writable pollfd for the still-owned stdout pipe.
            let ready = unsafe { libc::poll(&mut writable, 1, 0) };
            if ready < 0 && std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                return false;
            }
            assert!(
                ready >= 0,
                "stdout poll failed: {}",
                std::io::Error::last_os_error()
            );
            assert_eq!(
                writable.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL),
                0
            );
            ready == 0
        }),
        "stdout never reached backpressure"
    );
    // SAFETY: only this exact, unreaped fixture child is signaled.
    let signaled = unsafe { libc::kill(child.child.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(signaled, 0);
    let code = exited(&mut child.child);
    assert!(
        lh_testkit::until(|| match socket.read(&mut [0; 1]) {
            Ok(0) => true,
            Ok(_) => false,
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
                false,
            Err(error) if error.kind() == ErrorKind::ConnectionReset => true,
            Err(error) => panic!("provider closure: {error}"),
        }),
        "cancellation did not close the incomplete provider stream"
    );
    drop((reader, writer));
    assert_eq!(code, Some(130));
    assert!(logged(tmp.path()).contains("Cancelled"));
    let log = records(&tmp.path().join("session/conversation.jsonl"));
    assert_eq!(
        log.iter()
            .filter(|record| record["type"] == "started")
            .count(),
        1
    );
    let done: Vec<_> = log
        .iter()
        .filter(|record| record["type"] == "done")
        .collect();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["error"], "Cancelled");
    assert_eq!(peer.stop().len(), 1);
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
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(vec![
        response(&chat(Some(json!([call(
            0,
            "one",
            "sh -c 'printf x >> counter'"
        )])))),
        response(&chat(Some(json!([call(
            0,
            "two",
            "sh -c 'printf y >> counter'"
        )])))),
        response(&chat(Some(json!([call(
            0,
            "three",
            "sh -c 'printf z >> counter'"
        )])))),
        response(&chat(Some(json!([call(
            0,
            "four",
            "sh -c 'printf w >> counter'"
        )])))),
        response(&chat(None)),
    ]);
    let mut config = lh_testkit::config(
        json!({"version":1,"endpoint":peer.url,"model":"fixture","allow_http":true,
        "environment":["/bin/sh","-c"],
        "policy":{"shell":{"sh -c 'printf x >> counter'": "allow"}},
        "api_key_command":"printenv FIRST_SYNTHETIC_KEY"}),
    );
    write(&tmp.path().join("config"), &config);
    let first = lh_testkit::output(
        lh(tmp.path())
            .env("FIRST_SYNTHETIC_KEY", "synthetic-first")
            .args(turn("config", "./session", "one")),
    );
    assert_eq!(first.status.code(), Some(4));
    config["profiles"]["fixture"]["api_key_command"] = "printenv SECOND_SYNTHETIC_KEY".into();
    let deny = json!({"shell": {"sh -c.*": "deny"}});
    for (policy, expected) in [(json!({}), 4), (deny, 0)] {
        config["policy"] = policy;
        write(&tmp.path().join("config"), &config);
        let result = lh_testkit::output(
            lh(tmp.path())
                .env("SECOND_SYNTHETIC_KEY", "synthetic-second")
                .args(turn("config", "./session", "new message")),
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
fn a_session_keeps_its_frame_until_the_config_is_applied() {
    let tmp = lh_testkit::tempdir();
    let replies = [chat(None), chat(None), stream("openai_responses", None)];
    let peer = Peer::start(replies.iter().map(|reply| response(reply)).collect());
    fs::write(tmp.path().join("rules.md"), "original instructions\n").unwrap();
    let config = lh_testkit::config(
        json!({"version":1,"endpoint":peer.url,"model":"fixture","allow_http":true,
        "rules":["rules.md"]}),
    );
    write(&tmp.path().join("config"), &config);
    let first = run_in(tmp.path());
    lh_testkit::succeeded(&first);
    let log = tmp.path().join("session/conversation.jsonl");
    let original = fs::read(&log).unwrap();
    // The profile's key belongs to its endpoint, and requests go to the
    // frame's: a changed endpoint sends nothing until applied.
    let different = format!("{}/different", peer.url);
    let mut moved = config.clone();
    moved["profiles"]["fixture"]["endpoint"] = json!(different);
    write(&tmp.path().join("config"), moved);
    let result = run_in(tmp.path());
    assert_eq!(result.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("EndpointChanged"), "{stderr}");
    assert_eq!(fs::read(&log).unwrap(), original);
    // A changed wire, model or instructions reach the session only when
    // applied; until then each turn says what applying would cost.
    let mut changed = config.clone();
    changed["profiles"]["fixture"]["model"] = json!("different-model");
    changed["profiles"]["fixture"]["wire"] = json!("openai_responses");
    write(&tmp.path().join("config"), &changed);
    fs::write(tmp.path().join("rules.md"), "changed instructions\n").unwrap();
    let unapplied = run_in(tmp.path());
    lh_testkit::succeeded(&unapplied);
    let stdout = String::from_utf8_lossy(&unapplied.stdout);
    let warning = "config changed: `--profile fixture` applies it \
                   (changes wire, model, instructions; re-reads the conversation";
    assert!(stdout.contains(warning), "{stdout}");
    // Applied, another endpoint and wire continue the session.
    changed["profiles"]["fixture"]["endpoint"] = json!(different);
    write(&tmp.path().join("config"), &changed);
    let applied = lh_testkit::output(
        lh(tmp.path())
            .args(turn("config", "./session", "applied"))
            .args(["--profile", "fixture"]),
    );
    lh_testkit::succeeded(&applied);
    let stderr = String::from_utf8_lossy(&applied.stderr);
    let note = "lh: profile fixture: changes endpoint, wire, model, instructions; \
                re-reads the conversation";
    assert!(stderr.contains(note), "{stderr}");
    let frames: Vec<_> = (records(&log).into_iter())
        .filter(|r| r["type"] == "frame")
        .map(|r| (r["endpoint"].clone(), r["wire"].clone(), r["model"].clone()))
        .map(|(endpoint, wire, model)| [endpoint, wire, model])
        .collect();
    assert_eq!(
        frames,
        [
            [json!(peer.url), json!("chat_completions"), json!("fixture")],
            [
                json!(different),
                json!("openai_responses"),
                json!("different-model")
            ]
        ]
    );
    let requests = peer.finish();
    let bodies: Vec<Value> = (requests.iter())
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(bodies.len(), 3);
    // Until applied, all but the new messages is the same, byte for byte.
    let (mut before, mut after) = (bodies[0].clone(), bodies[1].clone());
    let (old, new) = (before["messages"].take(), after["messages"].take());
    assert_eq!(before.to_string(), after.to_string());
    assert_eq!(old.as_array().unwrap()[..], new.as_array().unwrap()[..2]);
    assert!(old.to_string().contains("original instructions"));
    // Applied, the whole conversation goes to the new endpoint, as its wire
    // sends it.
    assert!(
        requests[2].head.starts_with("POST /different "),
        "{}",
        requests[2].head
    );
    assert_eq!(bodies[2]["model"], "different-model");
    assert!(bodies[2].get("messages").is_none() && bodies[2]["input"].is_array());
    let input = bodies[2]["input"].to_string();
    assert!(
        input.contains("next message") && input.contains("applied"),
        "{input}"
    );
    assert!(bodies[2].to_string().contains("changed instructions"));
}

#[test]
fn another_model_drops_reasoning_only_where_the_wire_checks_the_model() {
    for wire in ["chat_completions", "openai_responses", "anthropic_messages"] {
        let tmp = lh_testkit::tempdir();
        let peer = Peer::start((0..2).map(|_| response(&stream(wire, None))).collect());
        let config = lh_testkit::config(json!({"version":1,"endpoint":peer.url,"model":"fixture",
            "allow_http":true,"wire":wire,"max_tokens":64}));
        write(&tmp.path().join("config"), &config);
        lh_testkit::succeeded(&run_in(tmp.path()));
        let mut changed = config.clone();
        changed["profiles"]["fixture"]["model"] = json!("different-model");
        write(&tmp.path().join("config"), &changed);
        let applied = lh_testkit::output(
            lh(tmp.path())
                .args(turn("config", "./session", "applied"))
                .args(["--profile", "fixture"]),
        );
        lh_testkit::succeeded(&applied);
        // Responses' reasoning goes back only to the model that wrote it;
        // Claude's API keeps what another model can read.
        let drops = wire == "openai_responses";
        let stderr = String::from_utf8_lossy(&applied.stderr);
        assert_eq!(
            stderr.contains("; leaves out reasoning"),
            drops,
            "{wire}: {stderr}"
        );
        let requests = peer.finish();
        let sent = body(&requests[1]).to_string();
        let sealed =
            sent.contains("opaque-synthetic-reasoning") || sent.contains("synthetic-signature");
        assert_eq!(sealed, wire != "chat_completions" && !drops, "{wire}");
        let unsent: Vec<_> = (records(&tmp.path().join("session/conversation.jsonl")).iter())
            .filter(|r| r["type"] == "attempt")
            .map(|r| r["unsent_thinking"].as_u64().unwrap_or(0))
            .collect();
        assert_eq!(unsent, [0, drops as u64], "{wire}");
    }
}

#[test]
fn returning_to_a_responses_model_restores_only_its_own_persisted_state() {
    let wire = "openai_responses";
    let replies = ["a", "b", "returned", "later"]
        .into_iter()
        .map(|name| {
            let reply = stream(wire, None)
                .replace("reasoning-fixture", &format!("reasoning-{name}"))
                .replace("message-fixture", &format!("message-{name}"))
                .replace("opaque-synthetic-reasoning", &format!("sealed-{name}"))
                .replace("\"finished\"", &json!(format!("answer-{name}")).to_string());
            reported(wire, &reply, 100)
        })
        .collect();
    let (tmp, peer) = fixture(
        replies,
        json!({"wire":wire,"model":"model-a","api_key_command":"printf synthetic-key"}),
    );
    lh_testkit::succeeded(&run(tmp.path(), "first"));
    let log = tmp.path().join("session/conversation.jsonl");
    for (model, prompt) in [("model-b", "second"), ("model-a", "return")] {
        let before = fs::read(&log).unwrap();
        let output = lh_testkit::output(
            lh(tmp.path())
                .args(turn("config", "./session", prompt))
                .args(["--model", model]),
        );
        lh_testkit::succeeded(&output);
        let stderr = String::from_utf8_lossy(&output.stderr);
        // B omits A's seal; returning A restores it but omits B's. The
        // unchanged omitted-reply count must not suppress the second warning.
        if model == "model-b" {
            assert!(stderr.contains("reasoning"), "{model}: {stderr}");
        } else {
            assert!(
                stderr.contains("; leaves out reasoning from 1 reply"),
                "{model}: {stderr}"
            );
        }
        assert!(stderr.contains("re-reads ~100 tokens"), "{stderr}");
        assert!(!stderr.contains('$'), "no price is known: {stderr}");
        assert!(fs::read(&log).unwrap().starts_with(&before));
    }
    let before = fs::read(&log).unwrap();
    let later = lh_testkit::output(
        lh(tmp.path())
            .args(turn("config", "./session", "later"))
            .args(["--model", "model-a"]),
    );
    lh_testkit::succeeded(&later);
    assert!(fs::read(&log).unwrap().starts_with(&before));
    let requests = peer.stop();
    assert_eq!(requests.len(), 4, "no fallback or extra inference");
    for (request, model) in requests
        .iter()
        .zip(["model-a", "model-b", "model-a", "model-a"])
    {
        assert_eq!(body(request)["model"], model);
        assert!(request.head.contains("Bearer synthetic-key"));
    }
    let b = body(&requests[1])["input"].to_string();
    assert!(b.contains("answer-a") && !b.contains("sealed-a"), "{b}");
    let a = body(&requests[2])["input"].clone();
    assert!(a.to_string().contains("answer-b"));
    assert!(a.to_string().contains("sealed-a"));
    assert!(!a.to_string().contains("sealed-b"));
    let log = records(&log);
    let states: Vec<_> = log
        .iter()
        .filter_map(|r| r["message"]["provider_state"].as_object())
        .collect();
    assert_eq!(states.len(), 4);
    assert_eq!(states[0]["model"], "model-a");
    assert_eq!(states[1]["model"], "model-b");
    assert_eq!(states[0]["output"][0]["encrypted_content"], "sealed-a");
    assert_eq!(states[1]["output"][0]["encrypted_content"], "sealed-b");
    for item in states[0]["output"].as_array().unwrap() {
        assert!(a.as_array().unwrap().contains(item), "{a}");
    }
    let attempts: Vec<_> = log.iter().filter(|r| r["type"] == "attempt").collect();
    assert_eq!(attempts.len(), 4);
    let unsent: Vec<_> = attempts
        .iter()
        .map(|r| r["unsent_thinking"].as_u64().unwrap_or(0))
        .collect();
    assert_eq!(unsent, [0, 1, 1, 1]);
    for attempt in attempts {
        assert_eq!(attempt["usage"]["prompt_tokens"], 100);
        assert!(attempt["usage"]["cost"].is_null());
        assert!(attempt["cost_usd_estimate"].is_null(), "{attempt}");
    }
    assert_prefix_stable(wire, &requests[2..]);
}

#[test]
fn new_instructions_say_they_drop_claudes_thinking() {
    let tmp = lh_testkit::tempdir();
    let wire = "anthropic_messages";
    let peer = Peer::start((0..2).map(|_| response(&stream(wire, None))).collect());
    let config = lh_testkit::config(json!({"version":1,"endpoint":peer.url,"model":"fixture",
        "allow_http":true,"wire":wire,"max_tokens":64}));
    write(&tmp.path().join("config"), &config);
    lh_testkit::succeeded(&run_in(tmp.path()));
    // Thinking goes back only while the prefix before it, the system
    // message included, is the same: the note says so before it applies.
    fs::write(tmp.path().join("rules.md"), "new rules").unwrap();
    let mut changed = config.clone();
    changed["profiles"]["fixture"]["rules"] = json!(["rules.md"]);
    write(&tmp.path().join("config"), &changed);
    let applied = lh_testkit::output(
        lh(tmp.path())
            .args(turn("config", "./session", "applied"))
            .args(["--profile", "fixture"]),
    );
    lh_testkit::succeeded(&applied);
    let stderr = String::from_utf8_lossy(&applied.stderr);
    assert!(stderr.contains("; leaves out reasoning"), "{stderr}");
    peer.finish();
    let unsent: Vec<_> = (records(&tmp.path().join("session/conversation.jsonl")).iter())
        .filter(|r| r["type"] == "attempt")
        .map(|r| r["unsent_thinking"].as_u64().unwrap_or(0))
        .collect();
    assert_eq!(unsent, [0, 1]);
}

#[test]
fn a_run_never_guesses_a_profile_for_a_session() {
    let (tmp, peer) = fixture(
        vec![response(&chat(None)), response(&chat(None))],
        json!({}),
    );
    assert!(run(tmp.path(), "first").status.success());
    // The session's profile is gone: `run` names the problem, not another key.
    let mut config = lh_testkit::config(json!({"endpoint":peer.url,"model":"fixture",
        "allow_http":true}));
    let profile = config["profiles"]["fixture"].take();
    config["profiles"] = json!({"renamed": profile, "spare": profile});
    write(&tmp.path().join("config"), &config);
    let result = run(tmp.path(), "second");
    assert_eq!(result.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("UnknownProfile"), "{stderr}");
    let named = lh_testkit::output(
        lh(tmp.path())
            .args(turn("config", "./session", "second"))
            .args(["--profile", "renamed"]),
    );
    lh_testkit::succeeded(&named);
    assert_eq!(peer.finish().len(), 2);
}

#[test]
fn a_prompt_file_of_dash_is_stdin() {
    let replies = (0..2).map(|_| response(&chat(None))).collect();
    let (tmp, peer) = fixture(replies, json!({}));
    fs::write(tmp.path().join("task.md"), "from a file").unwrap();
    let file = lh_testkit::output(lh(tmp.path()).args([
        "run",
        "--config",
        "config",
        "--session",
        "./s",
        "--prompt-file",
        "task.md",
    ]));
    lh_testkit::succeeded(&file);
    fs::write(tmp.path().join("piped"), "from stdin").unwrap();
    let piped = fs::File::open(tmp.path().join("piped")).unwrap();
    let stdin = lh_testkit::output(
        lh(tmp.path())
            .args([
                "run",
                "--config",
                "config",
                "--session",
                "./s",
                "--prompt-file",
                "-",
            ])
            .stdin(std::process::Stdio::from(piped)),
    );
    lh_testkit::succeeded(&stdin);
    let requests = peer.finish();
    let last = |n: usize| String::from_utf8_lossy(&requests[n].body).into_owned();
    assert!(last(0).contains("from a file") && last(1).contains("from stdin"));
}

#[test]
fn a_config_edit_continues_the_session() {
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(vec![
        response(&chat(None)),
        response(&chat(Some(json!([call(0, "where", "pwd")])))),
        response(&chat(None)),
    ]);
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture",
        "allow_http":true,"policy":allow(),"command_output_bytes":32768}),
    );
    assert!(run_in(tmp.path()).status.success());
    let log = tmp.path().join("session/conversation.jsonl");
    let before = records(&log).len();
    // A config field no session records is not part of its identity, so the
    // edit continues the same log instead of failing.
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture",
        "allow_http":true,"policy":allow(),"command_output_bytes":4096}),
    );
    assert!(run_in(tmp.path()).status.success());
    assert!(records(&log).len() > before, "the turn continued the log");
    assert_eq!(prompts(&tmp.path().join("session")), 2);
    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    // A call still runs where lh runs, which is where the test started it.
    let root = tmp.path().canonicalize().unwrap();
    let at = format!("exit 0\n\n{}\n", root.display());
    assert_eq!(tool_result(&requests[2], "where"), at);
}

#[test]
fn damaged_history_is_never_repaired_or_executed() {
    for damage in ["interior", "wrong_result_id", "policy"] {
        let tmp = lh_testkit::tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(json!([call(
                0,
                "old",
                "sh -c 'printf x >> counter'"
            )])))),
            response(&chat(Some(json!([call(
                0,
                "old",
                "sh -c 'printf x >> counter'"
            )])))),
        ]);
        configure(
            tmp.path(),
            json!({"version":1,"endpoint":peer.url,"model":"fixture",
            "allow_http":true,"policy":allow()}),
        );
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
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(vec![response(&responses(None))]);
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture",
        "allow_http":true,"wire":"openai_responses"}),
    );
    assert!(run_in(tmp.path()).status.success());
    peer.finish();
    let log = tmp.path().join("session/conversation.jsonl");
    let original = records(&log);
    for damage in ["text", "extra", "wire", "calls", "instructions"] {
        let mut damaged = original.clone();
        let message = &mut damaged
            .iter_mut()
            .find(|r| r["message"]["role"] == "assistant")
            .unwrap()["message"];
        match damage {
            "text" => message["content"] = "forged text".into(),
            "extra" => message["provider_state"]["extra"] = true.into(),
            "wire" => message["provider_state"]["wire"] = "chat_completions".into(),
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
        let tmp = lh_testkit::tempdir();
        // Billed, then refused: the attempt keeps what it cost. A duplicate
        // is retried, each attempt as refused as the first.
        let refused = response(
            &(events(&[
                json!({"choices":[{"index":0,"delta":{"tool_calls":[call(
                    0,
                    if collision { "new" } else { "old" },
                    "sh -c 'printf x >> counter'"
                )]},"finish_reason":"tool_calls"}]}),
                json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2,
                    "total_tokens":12}}),
            ]) + "data: [DONE]\n\n"),
        );
        let mut replies = vec![
            response(&chat(Some(json!([call(
                0,
                "old",
                "sh -c 'printf x >> counter'"
            )])))),
            response(&chat(None)),
        ];
        replies.extend(vec![refused; if collision { 1 } else { 1 + RETRIES }]);
        let peer = Peer::start(replies);
        configure(
            tmp.path(),
            json!({"version":1,"endpoint":peer.url,"model":"fixture",
            "allow_http":true,"policy":allow()}),
        );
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
        } else {
            let log = records(&tmp.path().join("session/conversation.jsonl"));
            let attempt = log.iter().rfind(|r| r["type"] == "attempt").unwrap();
            assert_eq!(attempt["error"], "DuplicateToolCall");
            assert_eq!(attempt["usage"]["prompt_tokens"], 10);
        }
        peer.finish();
    }
}

/// A peer and a config that allows the fixtures' commands, in a fresh directory.
fn fixture(replies: Vec<Vec<u8>>, extra: Value) -> (lh_testkit::TempDir, Peer) {
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(replies);
    let mut config = json!({"version":1,"endpoint":peer.url,"model":"fixture",
        "allow_http":true,"policy":allow()});
    config
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    configure(tmp.path(), config);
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

/// Claude takes no reply to continue from: a broken stream drops what it
/// showed, and the retry sends the same request.
#[test]
fn a_broken_claude_stream_starts_over() {
    let wire = "anthropic_messages";
    let truncated = lh_testkit::named(&[
        json!({"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"usage":{"input_tokens":3,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"shown-text"}}),
    ]);
    let (tmp, peer) = fixture(
        vec![response(&truncated), response(&stream(wire, None))],
        json!({"wire":wire}),
    );
    let output = run_in(tmp.path());
    lh_testkit::succeeded(&output);
    assert_eq!(
        (kinds(&output, "attempt"), kinds(&output, "dropped")),
        (2, 1)
    );
    let requests = peer.finish();
    assert_eq!(requests[0].body, requests[1].body);
    let log = fs::read_to_string(tmp.path().join("session/conversation.jsonl")).unwrap();
    assert!(!log.contains("shown-text"));
}

/// Each retry drops what a broken Claude stream showed; with no retry left,
/// it fails, and nothing more is dropped.
#[test]
fn a_broken_claude_stream_out_of_retries_drops_nothing_more() {
    let truncated = lh_testkit::named(&[
        json!({"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"usage":{"input_tokens":3,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"shown-text"}}),
    ]);
    let (tmp, peer) = fixture(
        vec![response(&truncated); 1 + RETRIES],
        json!({"wire":"anthropic_messages"}),
    );
    let output = run_in(tmp.path());
    assert_eq!(output.status.code(), Some(1));
    // Each retry was preceded by a drop, and the last attempt by none: a drop
    // follows the attempt it undoes, before the next request. The live
    // follower may replay earlier attempts' lines after the last one (ledger
    // RT07, M16), each from its `requested`, so only what comes before such a
    // replay is the last attempt's own; the log's attempts count the retries.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let types: Vec<String> = (stdout.lines())
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["type"].to_string())
        .collect();
    let last = types.iter().rposition(|t| t == "\"attempt\"").unwrap();
    assert!(types[..last].contains(&"\"dropped\"".into()), "{stdout}");
    let mut own = (types[last + 1..].iter()).take_while(|t| *t != "\"requested\"");
    assert!(!own.any(|t| t == "\"dropped\""), "{stdout}");
    let log = records(&tmp.path().join("session/conversation.jsonl"));
    let retried: Vec<_> = (log.iter())
        .filter(|r| r["type"] == "attempt")
        .map(|r| !r["retry_ms"].is_null())
        .collect();
    let mut expected = vec![true; RETRIES];
    expected.push(false);
    assert_eq!(retried, expected);
    peer.finish();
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

#[test]
fn persisted_thought_only_chat_work_continues_with_a_native_tool_loop() {
    let truncated = events(&[
        json!({"choices":[{"index":0,"delta":{"reasoning":"half a thought"},"finish_reason":null}]}),
    ]);
    let (tmp, source) = fixture(
        vec![
            response(&chat(Some(json!([call(
                0,
                "old-work",
                "sh -c 'printf prior-work; printf x >> counter'"
            )])))),
            response(&truncated),
        ],
        json!({}),
    );
    let native = Peer::start(vec![
        response(&stream(
            "anthropic_messages",
            Some(json!([call(
                0,
                "new-work",
                "sh -c 'printf destination-work; printf y >> counter'"
            )])),
        )),
        answer("anthropic_messages", "continued"),
    ]);
    let mut config: Value =
        serde_json::from_slice(&fs::read(tmp.path().join("config")).unwrap()).unwrap();
    config["default"] = json!("fixture");
    config["profiles"]["native"] = json!({"endpoint":native.url,"model":"native-fixture",
        "wire":"anthropic_messages","max_tokens":1024});
    write(&tmp.path().join("config"), config);
    let first = run(tmp.path(), "original task");
    assert_eq!(first.status.code(), Some(1));
    // The thought-only reply broke; its continuations found no provider.
    let attempts = records(&tmp.path().join("session/conversation.jsonl"));
    assert!(
        (attempts.iter()).any(|r| r["type"] == "attempt" && r["error"] == "IncompleteStream"),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(source.stop().len(), 2);
    let log = tmp.path().join("session/conversation.jsonl");
    let before = fs::read(&log).unwrap();
    let old = records(&log);
    let thought = old
        .iter()
        .find(|r| r["message"]["reasoning"] == "half a thought")
        .unwrap();
    assert_eq!(thought["message"]["content"], "");
    let resumed = lh_testkit::output(
        lh(tmp.path())
            .args(turn("config", "./session", "continue natively"))
            .args(["--profile", "native"]),
    );
    lh_testkit::succeeded(&resumed);
    let stderr = String::from_utf8_lossy(&resumed.stderr);
    assert!(
        stderr.contains("; leaves out reasoning from 1 reply"),
        "{stderr}"
    );
    assert_eq!(fs::read(tmp.path().join("counter")).unwrap(), b"xy");
    assert!(fs::read(&log).unwrap().starts_with(&before));
    let requests = native.stop();
    assert_eq!(requests.len(), 2);
    let sent = body(&requests[0]);
    let text = sent.to_string();
    for kept in [
        "original task",
        "prior-work",
        "continue natively",
        "old-work",
    ] {
        assert!(text.contains(kept), "{sent}");
    }
    assert!(!text.contains("half a thought"), "{sent}");
    for request in &requests {
        let sent = body(request);
        for message in sent["messages"].as_array().unwrap() {
            if message["role"] == "assistant" {
                let blocks = message["content"].as_array().unwrap();
                assert!(!blocks.is_empty(), "{sent}");
                assert!(
                    blocks.iter().all(|block| {
                        block["type"] != "text"
                            || !block["text"].as_str().unwrap().trim().is_empty()
                    }),
                    "{sent}"
                );
            }
        }
    }
    assert!(tool_result(&requests[1], "new-work").contains("destination-work"));
    assert_prefix_stable("anthropic_messages", &requests);
    let after = records(&log);
    assert!(
        after.contains(thought),
        "stored thinking is never projected away"
    );
    let attempts: Vec<_> = after.iter().filter(|r| r["type"] == "attempt").collect();
    // The first run's two replies, the broken one's retries, then two here.
    assert_eq!(attempts.len(), 2 + RETRIES + 2);
    for attempt in &attempts[2 + RETRIES..] {
        assert_eq!(attempt["unsent_thinking"], 1, "{attempt}");
    }
}

#[test]
fn blank_final_replies_retry_without_changing_history_on_each_wire() {
    for wire in ["chat_completions", "openai_responses", "anthropic_messages"] {
        let (tmp, peer) = fixture(
            vec![
                answer(wire, ""),
                answer(wire, " \t\n "),
                answer(wire, "usable answer"),
            ],
            json!({"wire":wire}),
        );
        let output = run(tmp.path(), "answer");
        lh_testkit::succeeded(&output);
        let requests = peer.stop();
        assert_eq!(requests.len(), 3, "{wire}");
        assert_eq!(requests[0].body, requests[1].body, "{wire}");
        assert_eq!(requests[1].body, requests[2].body, "{wire}");
        let log = records(&tmp.path().join("session/conversation.jsonl"));
        let attempts: Vec<_> = log.iter().filter(|r| r["type"] == "attempt").collect();
        assert_eq!(attempts.len(), 3);
        for (attempt, delay) in attempts[..2].iter().zip([500, 1000]) {
            assert_eq!(attempt["error"], "EmptyResponse", "{wire}: {attempt}");
            assert_eq!(attempt["retry_ms"], delay);
        }
        assert!(attempts[2]["error"].is_null());
        let replies: Vec<_> = log
            .iter()
            .filter(|r| r["message"]["role"] == "assistant")
            .collect();
        assert_eq!(replies.len(), 1, "{wire}");
        assert_eq!(replies[0]["message"]["content"], "usable answer");
    }
}

#[test]
fn a_completed_thought_only_chat_reply_retries_without_keeping_the_thought() {
    let blank = events(&[
        json!({"choices":[{"index":0,"delta":{"reasoning":"not a final answer","content":" \t"},"finish_reason":"stop"}]}),
    ]) + "data: [DONE]\n\n";
    let (tmp, peer) = fixture(
        vec![
            response(&blank),
            answer("chat_completions", "usable answer"),
        ],
        json!({}),
    );
    lh_testkit::succeeded(&run(tmp.path(), "answer"));
    let requests = peer.stop();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body, requests[1].body);
    let log = records(&tmp.path().join("session/conversation.jsonl"));
    let attempts: Vec<_> = log.iter().filter(|r| r["type"] == "attempt").collect();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["error"], "EmptyResponse");
    assert_eq!(attempts[0]["retry_ms"], 500);
    assert!(attempts[1]["error"].is_null());
    let replies: Vec<_> = log
        .iter()
        .filter(|r| r["message"]["role"] == "assistant")
        .collect();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["message"]["content"], "usable answer");
    assert!(replies[0]["message"]["reasoning"].is_null());
    assert!(
        !serde_json::to_string(&log)
            .unwrap()
            .contains("not a final answer")
    );
}

/// The log alone answers the questions an analysis asks of a past session:
/// what answered, which turn each record belongs to, which request each reply
/// came from, what each command did, and how the turn ended.
#[test]
fn the_log_numbers_turns_and_carries_the_facts() {
    let tmp = lh_testkit::tempdir();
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
            "policy":allow(),"reasoning_effort":"high"}),
    );
    let args = turn("config", "./session", "fixture");
    let output = lh_testkit::output(lh(tmp.path()).args(args).args(["--effort", "low"]));
    lh_testkit::succeeded(&output);
    let url = peer.url.clone();
    peer.finish();
    let log = records(&tmp.path().join("session/conversation.jsonl"));
    // What answered: the header, what requests carry, then the settings.
    assert_eq!(
        (log[0]["type"].as_str(), log[0]["version"].as_u64()),
        (Some("session"), Some(13))
    );
    assert_eq!(
        (log[1]["type"].as_str(), log[1]["model"].as_str()),
        (Some("frame"), Some("fixture"))
    );
    assert_eq!(
        (&log[1]["endpoint"], &log[1]["wire"]),
        (&json!(url), &json!("chat_completions"))
    );
    assert_eq!(log[1]["effort"], "low", "the explicit effort");
    assert_eq!(log[2]["type"], "settings");
    assert_eq!(
        (&log[2]["profile"], &log[2]["effort"]),
        (&json!("fixture"), &json!("low"))
    );
    let started = &log[3];
    assert_eq!(started["type"], "started");
    assert!(started["at_ms"].is_u64());
    // Every reply follows the attempt that brought it.
    let kinds: Vec<&str> = (log[4..].iter())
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
            !["requested", "generating", "text", "reasoning", "warning"]
                .contains(&event["type"].as_str().unwrap())
        })
        .collect();
    assert_eq!(printed, log[2..]);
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
        let tmp = lh_testkit::tempdir();
        configure(
            tmp.path(),
            json!({"version":1,"endpoint":endpoint,"model":"fixture",
                "allow_http":true,"policy":allow()}),
        );
        let mut child = lh(tmp.path())
            .args(turn("config", "./session", "next message"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut socket = lh_testkit::accept(&listener);
        lh_testkit::read_request(&mut socket);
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
        // Past the idle limit, `IDLE_TIMEOUT_S`.
        let silence = || lh_testkit::advance(tmp.path(), Duration::from_secs(121));
        if stall {
            socket.write_all(piece.as_bytes()).unwrap();
            lh_testkit::until_closed(&mut socket, silence);
            // The retries find no server.
            drop(listener);
        } else {
            // Each gap is under the idle limit; all of them are far over it.
            for _ in 0..pieces {
                lh_testkit::advance(tmp.path(), Duration::from_secs(20));
                socket.write_all(piece.as_bytes()).unwrap();
                // The next gap starts once this piece is through.
                let text = |line: &str| line.contains(r#""type":"text""#);
                assert!(lines.by_ref().any(|line| text(&line.unwrap())));
            }
            socket.write_all(chat(None).as_bytes()).unwrap();
        }
        let rest: Vec<String> = lines.map(Result::unwrap).collect();
        let status = child.wait().unwrap();
        let mut stderr = String::new();
        child.stderr.unwrap().read_to_string(&mut stderr).unwrap();
        assert_eq!(status.success(), !stall, "{stderr}");
        let first = (rest.iter()).find(|line| line.contains(r#""type":"attempt""#));
        let timed_out = first.is_some_and(|line| line.contains(r#""error":"RequestTimeout""#));
        assert_eq!(timed_out, stall, "{rest:?}");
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
        lh_testkit::read_request(&mut socket);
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
        sender.send(lh_testkit::read_request(&mut socket)).unwrap();
        let _ = socket.write_all(&response(&chat(None)));
    });
    let tmp = lh_testkit::tempdir();
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":endpoint,"model":"fixture",
            "allow_http":true,"policy":allow()}),
    );
    let mut child = lh(tmp.path())
        .args(turn("config", "./session", "first"))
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
    let rest = thread::spawn(move || lines.for_each(drop));
    assert_eq!(exited(&mut child), Some(130));
    lh_testkit::joined(rest);
    let output = run_in(tmp.path());
    lh_testkit::succeeded(&output);
    let request = next.recv_timeout(lh_testkit::HANG).unwrap();
    lh_testkit::joined(serving);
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
                call(0, "one", "sh -c 'printf x >> counter'"),
                call(1, "two", "sh -c 'printf y >> counter'")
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
    lh_testkit::succeeded(&output);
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
        format!("{interrupted}\nthe output so far is input \"0\"")
    );
    assert_eq!(messages[4]["content"], interrupted);
    // The result's record stays local.
    assert!(messages[3].get("result").is_none());
    // Nothing ran again.
    assert_eq!(fs::read(tmp.path().join("counter")).unwrap(), b"xy");
}

#[test]
fn json_streams_reasoning_records_it_and_replays_it_from_the_session() {
    let tmp = lh_testkit::tempdir();
    let stream = events(&[
        json!({"choices":[{"index":0,"delta":{"reasoning":"weighing options"},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{"content":"finished"},"finish_reason":"stop"}]}),
    ]) + "data: [DONE]\n\n";
    let peer = Peer::start(vec![response(&stream), response(&chat(None))]);
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture",
        "allow_http":true,"policy":allow()}),
    );
    let output = run_in(tmp.path());
    lh_testkit::succeeded(&output);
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
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture",
        "allow_http":true,"policy":allow(),"reasoning_effort":"medium"}),
    );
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
        lh_testkit::output(&mut command)
    };
    assert!(run("./session", None).status.success());
    assert!(run("./flagged", Some("default")).status.success());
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

/// Claude over OpenRouter: the cache marker goes in every request, the cache
/// counts reach the log, and the signed thinking goes back whole.
#[test]
fn claude_over_openrouter_sends_the_cache_marker_logs_its_counts_and_signed_thinking_back() {
    let thinking = |detail: Value| json!({"choices":[{"index":0,"delta":{"reasoning":detail["text"].as_str().unwrap_or(""),"reasoning_details":[detail]}}]});
    let text = |text: &str| json!({"type":"reasoning.text","text":text,"format":"anthropic-claude-v1","index":0});
    let mut first = events(&[
        thinking(text("Let me ")),
        thinking(text("look.")),
        thinking(
            json!({"type":"reasoning.text","signature":"c3luLXNpZw==","format":"anthropic-claude-v1","index":0}),
        ),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[call(0, "call-1", "true")]},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":20,
            "prompt_tokens_details":{"cached_tokens":800,"cache_write_tokens":150}}}),
    ]);
    first += "data: [DONE]\n\n";
    let cache = json!({"cache_control":{"type":"ephemeral","ttl":"1h"}});
    let (tmp, peer) = fixture(
        vec![response(&first), response(&chat(None))],
        json!({"extra_body":cache}),
    );
    lh_testkit::succeeded(&run_in(tmp.path()));
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(body(request)["cache_control"], cache["cache_control"]);
    }
    assert_prefix_stable("chat_completions", &requests);
    let log = records(&tmp.path().join("session/conversation.jsonl"));
    let usage = &log.iter().find(|r| r["type"] == "attempt").unwrap()["usage"];
    assert_eq!(
        (
            usage["cached_tokens"].as_u64(),
            usage["cache_write_tokens"].as_u64()
        ),
        (Some(800), Some(150))
    );
    // The fragments of one block go back as one, with its signature, in
    // place of the plain text.
    let reply = &body(&requests[1])["messages"][2];
    assert_eq!(reply["role"], "assistant");
    assert_eq!(
        reply["reasoning_details"],
        json!([{"type":"reasoning.text","text":"Let me look.","signature":"c3luLXNpZw==",
            "format":"anthropic-claude-v1","index":0}])
    );
    assert!(reply.get("reasoning").is_none(), "{reply}");
}

/// A reply that thinks, signed `sig`, then answers `text` or makes `calls`.
fn thought(sig: &str, end: Value) -> String {
    let detail = json!({"type":"reasoning.text","text":"hm","signature":sig,"index":0});
    let thinking = json!({"choices":[{"index":0,"delta":{"reasoning_details":[detail]}}]});
    events(&[
        thinking,
        json!({"choices":[{"index":0,"delta":end["delta"],
        "finish_reason":end["finish_reason"]}]}),
    ]) + "data: [DONE]\n\n"
}
/// Which assistant messages a request sends with their thinking.
fn signed(captured: &lh_testkit::Captured) -> Vec<bool> {
    let body = body(captured);
    let replies = body["messages"].as_array().unwrap().iter();
    (replies.filter(|m| m["role"] == "assistant"))
        .map(|m| m.get("reasoning_details").is_some())
        .collect()
}

/// Signed thinking goes back only while everything sent before it is
/// unchanged: new tools or an edit before two replies stop both.
#[test]
fn signed_thinking_goes_back_only_while_what_came_before_is_unchanged() {
    let calls =
        json!({"delta":{"tool_calls":[call(0, "call-1", "true")]},"finish_reason":"tool_calls"});
    let text = json!({"delta":{"content":"done"},"finish_reason":"stop"});
    for change in ["none", "tools", "edit"] {
        let replies = vec![
            response(&thought("one", calls.clone())),
            response(&thought("two", text.clone())),
            response(&chat(None)),
        ];
        let (tmp, peer) = fixture(replies, json!({}));
        lh_testkit::succeeded(&run_in(tmp.path()));
        let log = tmp.path().join("session/conversation.jsonl");
        match change {
            // A limit the shell tool's schema names, applied below.
            "tools" => configure(
                tmp.path(),
                json!({"version":1,"endpoint":peer.url,"model":"fixture",
                    "allow_http":true,"policy":allow(),"command_timeout_s":61}),
            ),
            // As the edit view writes it: the first prompt changed, the rest
            // kept.
            "edit" => {
                let edit =
                    json!({"type":"edit","messages":[0,{"role":"user","content":"edited"},2,3,4]});
                let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
                std::io::Write::write_all(&mut file, format!("{edit}\n").as_bytes()).unwrap();
            }
            _ => {}
        }
        let mut next = lh(tmp.path());
        next.args(turn("config", "./session", "next message"));
        if change == "tools" {
            next.args(["--profile", "fixture"]);
        }
        lh_testkit::succeeded(&lh_testkit::output(&mut next));
        let requests = peer.finish();
        assert_eq!(requests.len(), 3, "{change}");
        assert_eq!(signed(&requests[1]), [true], "{change}");
        let kept = change == "none";
        assert_eq!(signed(&requests[2]), [kept, kept], "{change}");
        if kept {
            assert_prefix_stable("chat_completions", &requests);
        }
    }
}

/// A compaction keeps the summary but not what came before it: the summary's
/// thinking stops, and a reply after it goes back.
#[test]
fn a_compacted_summary_does_not_send_its_thinking_back() {
    let text = |text: &str| json!({"delta":{"content":text},"finish_reason":"stop"});
    let replies = vec![
        reported("chat_completions", &thought("one", text("first")), 100),
        response(&thought("sum", text("the summary"))),
        response(&thought("three", text("second"))),
        response(&chat(None)),
    ];
    let (tmp, peer) = fixture(replies, json!({"compact_threshold":100}));
    lh_testkit::succeeded(&run_in(tmp.path()));
    let output = run_in(tmp.path());
    lh_testkit::succeeded(&output);
    assert_eq!(kinds(&output, "compacting"), 1);
    lh_testkit::succeeded(&run_in(tmp.path()));
    let requests = peer.finish();
    assert_eq!(requests.len(), 4);
    // The compaction request sends the history as it was.
    assert_eq!(signed(&requests[1]), [true]);
    // After it, the summary goes without its thinking; the reply after the
    // summary with its own.
    assert_eq!(signed(&requests[2]), [false]);
    assert_eq!(signed(&requests[3]), [false, true]);
}

/// A provider's wait after 429 or 5xx: a retry waits at least that long, and
/// a wait longer than the longest retry delay, 8s, fails at once, naming it.
#[test]
fn a_provider_wait_is_kept_or_ends_the_call() {
    let busy = |status: &str, wait: u64| {
        format!(
            "HTTP/1.1 {status}\r\nRetry-After: {wait}\r\nRequest-Id: req-{wait}\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    };
    let (tmp, peer) = fixture(
        vec![
            busy("429 Too Many Requests", 3),
            response(&chat(None)),
            busy("503 Unavailable", 9),
        ],
        json!({}),
    );
    let output = run_in(tmp.path());
    lh_testkit::succeeded(&output);
    let log = records(&tmp.path().join("session/conversation.jsonl"));
    let attempts: Vec<_> = log.iter().filter(|r| r["type"] == "attempt").collect();
    assert_eq!(attempts[0]["retry_ms"], 3000);
    assert_eq!(
        attempts[0]["detail"],
        "HttpStatus · status 429 · retry after 3s · request id req-3"
    );
    let output = run_in(tmp.path());
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("  retry after: 9s\n  request id: req-9"),
        "{stderr}"
    );
    assert_eq!(peer.finish().len(), 3);
}

/// A wait too long for a u64 is still longer than any retry allows: the call
/// fails at once, and the error names the longest wait.
#[test]
fn a_wait_too_long_to_count_fails_the_call_at_once() {
    let reply = b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 99999999999999999999\r\n\
        Content-Length: 0\r\nConnection: close\r\n\r\n";
    let (tmp, peer) = fixture(vec![reply.to_vec()], json!({}));
    let output = run_in(tmp.path());
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(peer.finish().len(), 1);
    let log = records(&tmp.path().join("session/conversation.jsonl"));
    let attempt = log.iter().find(|r| r["type"] == "attempt").unwrap();
    assert!(attempt["retry_ms"].is_null(), "{attempt}");
    assert_eq!(
        attempt["detail"],
        "HttpStatus · status 429 · retry after 18446744073709551615s"
    );
}

fn error_reply(status: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

#[test]
fn model_requests_are_not_capped_by_a_step_budget() {
    let tmp = lh_testkit::tempdir();
    // Far more requests than the removed 16/128 model-request bound: the turn
    // keeps going until the model stops calling tools.
    let mut replies: Vec<Vec<u8>> = (0..20)
        .map(|i| {
            response(&chat(Some(json!([call(
                0,
                &format!("call-{i}"),
                "sh -c 'printf x >> counter'"
            )]))))
        })
        .collect();
    replies.push(response(&chat(None)));
    let peer = Peer::start(replies);
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture",
        "allow_http":true,"policy":allow()}),
    );
    let output = run(tmp.path(), "fixture");
    lh_testkit::succeeded(&output);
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
    let usage = json!({"input_tokens":prompt,"output_tokens":5});
    let count = values.len();
    let last = &mut values[count - 1];
    match wire {
        "chat_completions" => last["usage"] = json!({"prompt_tokens":prompt,"completion_tokens":5}),
        "openai_responses" => last["response"]["usage"] = usage,
        // Claude counts in `message_delta`, before `message_stop`.
        _ => values[count - 2]["usage"] = usage,
    }
    let done = if chat { "data: [DONE]\n\n" } else { "" };
    response(&(events(&values) + done))
}
/// The roles and texts a request sends: on Responses, the system message is
/// the `instructions`; on Claude, the `system`.
fn sent(wire: &str, captured: &lh_testkit::Captured) -> Vec<(String, String)> {
    let body = body(captured);
    let (key, mut sent) = match wire {
        "chat_completions" => ("messages", Vec::new()),
        "anthropic_messages" => {
            let system = body["system"][0]["text"].as_str().unwrap().to_owned();
            ("messages", vec![("system".to_owned(), system)])
        }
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
    for wire in ["chat_completions", "openai_responses", "anthropic_messages"] {
        let calls = json!([call(0, "call-1", "echo tool-output")]);
        let replies = vec![
            reported(wire, &stream(wire, Some(calls)), 100),
            answer(wire, "the summary"),
            answer(wire, "after the compaction"),
            answer(wire, "second answer"),
        ];
        // The config's own prompts replace the built-in ones.
        let extra = json!({"wire":wire,"compact":["snips/compact"],"resume":["snips/resume"],"compact_threshold":100});
        let (tmp, peer) = fixture(replies, extra);
        fs::create_dir(tmp.path().join("snips")).unwrap();
        fs::write(tmp.path().join("snips/compact"), "Summarize.").unwrap();
        fs::write(tmp.path().join("snips/resume"), "Go on.").unwrap();
        // Text mode: the summary is not the answer.
        let output =
            lh_testkit::output(lh(tmp.path()).args(&turn("config", "./session", "first")[..7]));
        lh_testkit::succeeded(&output);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "after the compaction\n",
            "{wire}"
        );
        lh_testkit::succeeded(&run(tmp.path(), "second"));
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
        // The summary's thinking came after history the compaction removed,
        // so it is no longer sent, and each request after says so.
        let unsent: Vec<_> = (records.iter())
            .filter(|r| r["type"] == "attempt")
            .map(|r| r["unsent_thinking"].as_u64().unwrap_or(0))
            .collect();
        match wire {
            "anthropic_messages" => assert_eq!(unsent, [0, 0, 1, 1]),
            _ => assert_eq!(unsent, [0; 4], "{wire}"),
        }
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
    lh_testkit::succeeded(&output);
    assert_eq!(kinds(&output, "compacting"), 1);
    let compacted = String::from_utf8_lossy(&output.stdout);
    assert!(
        compacted.contains(r#""type":"compacted","removed":0,"error":"HttpStatus""#),
        "{compacted}"
    );
    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    // Without a `compact` snippet the built-in prompt is sent; the failure left the
    // conversation as it was.
    let prompt = sent(wire, &requests[1]).pop().unwrap().1;
    assert_eq!(
        prompt,
        include_str!("../../crates/lh-host/src/prompts/compact.md")
    );
    let after = String::from_utf8_lossy(&requests[2].body).into_owned();
    assert!(after.contains("tool-output"), "{after}");
    assert!(!after.contains("The context is nearly full"), "{after}");
}

#[test]
fn an_unusable_summary_restores_history_and_automatic_work_continues() {
    for wire in ["chat_completions", "openai_responses", "anthropic_messages"] {
        let empty = stream(wire, None).replace("\"finished\"", "\" \"");
        // The empty summary is retried until no retry is left.
        let mut replies = vec![reported(
            wire,
            &stream(wire, Some(json!([call(0, "work", "true")]))),
            100,
        )];
        replies.extend(vec![reported(wire, &empty, 100); 1 + RETRIES]);
        replies.push(answer(wire, "continued"));
        let (tmp, peer) = fixture(replies, json!({"wire":wire,"compact_threshold":100}));
        let output = run(tmp.path(), "work");
        lh_testkit::succeeded(&output);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(r#""type":"compacted","removed":0,"error":"EmptyResponse""#),
            "{wire}: {stdout}"
        );
        let mut requests = peer.finish();
        assert_eq!(requests.len(), 3 + RETRIES);
        requests.drain(1..2 + RETRIES);
        assert_prefix_stable(wire, &requests);
        assert!(!String::from_utf8_lossy(&requests[1].body).contains(COMPACT));
    }
}

/// A real OS write error after the summary request must stop the turn,
/// keep the performed work/accounting, and end the compaction activity.
#[test]
fn a_late_summary_log_failure_stops_without_repeating_effects() {
    use std::{
        io::Write,
        os::unix::process::CommandExt,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    const CAP: libc::rlim_t = 128 * 1024;
    let wire = "chat_completions";
    // Keep each SSE event below its independent bound; the assembled
    // summary is valid but too large for the child's regular-file limit.
    let chunk = "summary-that-cannot-be-logged ".repeat(1024);
    let mut summary: Vec<Value> = (0..16)
        .map(|_| json!({"choices":[{"index":0,"delta":{"content":chunk}}]}))
        .collect();
    summary.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}));
    let replies = [
        reported(
            wire,
            &stream(
                wire,
                Some(json!([call(0, "work", "sh -c 'printf x >> counter'")])),
            ),
            100,
        ),
        reported(wire, &events(&summary), 100),
        // Surplus replies expose an unintended automatic continuation.
        answer(wire, "recovered"),
        answer(wire, "unintended second continuation"),
    ];
    let tmp = lh_testkit::tempdir();
    let count = Arc::new(AtomicUsize::new(0));
    let served = Arc::clone(&count);
    let peer = Peer::serve(replies.len(), move |n, stream| {
        served.fetch_add(1, Ordering::SeqCst);
        stream.write_all(&replies[n]).unwrap();
    });
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture", "allow_http":true,"policy":allow(),"compact_threshold":100}),
    );
    let mut command = lh(tmp.path());
    command.args(turn("config", "./session", "work"));
    // SAFETY: only this child changes its limit/signal disposition. On the
    // supported Darwin/Linux libcs these wrappers make nonallocating syscalls;
    // no shared Rust state is accessed between fork and exec.
    // Ignored SIGXFSZ survives exec, so exceeding the limit returns EFBIG
    // instead of killing the child. Pipes/sockets are not regular files.
    unsafe {
        command.pre_exec(|| {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if limit.rlim_max < CAP {
                return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
            }
            limit.rlim_cur = CAP;
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) == -1
                || libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = lh_testkit::output(&mut command);
    assert_eq!(output.status.code(), Some(1), "{:?}", output);
    assert_eq!(
        count.load(Ordering::SeqCst),
        2,
        "no inference after the write fails"
    );
    assert_eq!(fs::read(tmp.path().join("counter")).unwrap(), b"x");

    let session = tmp.path().join("session");
    let path = session.join("conversation.jsonl");
    let persisted = fs::read(&path).unwrap();
    assert!(persisted.len() < CAP as usize && persisted.ends_with(b"\n"));
    let log = records(&path);
    assert_eq!(log.last().unwrap()["type"], "attempt");
    assert_eq!(log.iter().filter(|r| r["type"] == "attempt").count(), 2);
    assert_eq!(log.last().unwrap()["usage"]["prompt_tokens"], 100);
    assert!(log.iter().any(|r| r["message"]["prompt"] == "compact"));
    assert!(log.iter().any(|r| r["message"]["role"] == "tool"));
    assert!(
        !log.iter()
            .any(|r| r["type"] == "edit" || r["type"] == "done")
    );
    let history =
        ::lh_host::session::history(&session, &::lh_host::cancel::Flag::new(false)).unwrap();
    assert!(
        history.open && !history.torn,
        "failed work is not persisted as Done"
    );
    assert_eq!(
        history.messages.last().unwrap().prompt,
        Some(lh_core::conversation::Prompt::Compact)
    );
    assert!(!String::from_utf8_lossy(&persisted).contains("summary-that-cannot-be-logged"));

    let output_events: Vec<Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let compacted = output_events.iter().find(|e| e["type"] == "compacted");
    assert!(
        compacted.is_some(),
        "a failed write must end compaction activity"
    );
    let compacted = compacted.unwrap();
    assert_eq!(compacted["removed"], 0);
    assert_eq!(compacted["error"], "IoError");
    assert!(
        compacted["detail"]
            .as_str()
            .unwrap()
            .contains(&format!("os error {}", libc::EFBIG)),
        "{compacted}"
    );
    let done = output_events.iter().find(|e| e["type"] == "done").unwrap();
    assert_eq!(done["error"], "IoError");
    assert_eq!(done["detail"], compacted["detail"]);

    // Reopening is like an interrupted turn, not an automatic repair or
    // replay: the written compaction prompt remains, followed by NEW work.
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture", "allow_http":true,"policy":allow()}),
    );
    lh_testkit::succeeded(&run(tmp.path(), "new work"));
    let requests = peer.stop();
    assert_eq!(requests.len(), 3);
    assert_eq!(sent(wire, &requests[1]).last().unwrap().1, COMPACT);
    let resumed = sent(wire, &requests[2]);
    assert_eq!(
        resumed[resumed.len() - 2..],
        [
            ("user".into(), COMPACT.into()),
            ("user".into(), "new work".into())
        ]
    );
    assert_eq!(fs::read(tmp.path().join("counter")).unwrap(), b"x");
    let recovered =
        ::lh_host::session::history(&session, &::lh_host::cancel::Flag::new(false)).unwrap();
    assert!(!recovered.open && !recovered.torn);
}

#[test]
fn a_summary_retry_preserves_the_request_frame_and_attempt_accounting() {
    for wire in ["chat_completions", "openai_responses", "anthropic_messages"] {
        let replies = vec![
            reported(
                wire,
                &stream(wire, Some(json!([call(0, "work", "true")]))),
                100,
            ),
            error_reply("503 Service Unavailable"),
            answer(wire, "summary after retry"),
            answer(wire, "continued"),
        ];
        let (tmp, peer) = fixture(replies, json!({"wire":wire,"compact_threshold":100}));
        let output = run(tmp.path(), "work");
        lh_testkit::succeeded(&output);
        let requests = peer.finish();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[1].body, requests[2].body, "{wire}");
        assert_prefix_stable(wire, &requests[..2]);
        let log = records(&tmp.path().join("session/conversation.jsonl"));
        let attempts: Vec<_> = log.iter().filter(|r| r["type"] == "attempt").collect();
        assert_eq!(
            attempts
                .iter()
                .map(|r| r["attempt"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [1, 1, 2, 1]
        );
        assert_eq!(attempts[1]["error"], "HttpStatus");
        assert_eq!(attempts[1]["retry_ms"], 500);
        assert_eq!(attempts.iter().filter(|r| !r["usage"].is_null()).count(), 3);
    }
}

/// A rejected summary must not execute even an allowed call, including one
/// before an unanswerable approval whose rollback could hide its effects.
fn rejected_summary_tools(asks: bool) {
    for wire in ["chat_completions", "openai_responses", "anthropic_messages"] {
        let mut calls = vec![call(
            0,
            "summary-effect",
            "sh -c 'printf side-effect > summary-marker'",
        )];
        if asks {
            calls.push(call(1, "summary-approval", "needs-approval"));
        }
        let replies = vec![
            reported(
                wire,
                &stream(wire, Some(json!([call(0, "work", "true")]))),
                100,
            ),
            reported(wire, &stream(wire, Some(json!(calls))), 100),
            answer(wire, "after rejection"),
            // A surplus reply lets unintended summary continuation finish,
            // so execution is diagnosed without waiting for a missing reply.
            answer(wire, "after old summary"),
        ];
        let (tmp, peer) = fixture(replies, json!({"wire":wire,"compact_threshold":100}));
        let output = run(tmp.path(), "work");
        lh_testkit::succeeded(&output);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !tmp.path().join("summary-marker").exists(),
            "{wire}, asks={asks}: {stdout}"
        );
        assert!(
            stdout.contains(r#""type":"compacted","removed":0,"error":"SummaryToolCall""#),
            "{stdout}"
        );
        let log = records(&tmp.path().join("session/conversation.jsonl"));
        assert_eq!(log.iter().filter(|r| r["type"] == "attempt").count(), 3);
        assert!(
            log.iter().any(|r| r["type"] == "edit"),
            "the prompt is rolled back"
        );
        let logged = serde_json::to_string(&log).unwrap();
        assert!(!logged.contains("summary-effect"));
        assert!(!logged.contains("summary-approval"));
        // Request accounting survives even though its unusable reply does not.
        assert!(
            log.iter()
                .filter(|r| r["type"] == "attempt")
                .all(|r| r["usage"]["prompt_tokens"] == 100)
        );
        let mut requests = peer.stop();
        assert_eq!(requests.len(), 3, "{wire}");
        let summary = requests.remove(1);
        assert_eq!(sent(wire, &summary).last().unwrap().1, COMPACT);
        // Both requests extend the original tool-bearing frame unchanged;
        // rollback removes only the compaction prompt, not performed work.
        assert_prefix_stable(wire, &requests);
        assert!(!String::from_utf8_lossy(&requests[1].body).contains("summary-effect"));
    }
}

#[test]
fn a_compaction_never_executes_a_summary_tool_call() {
    rejected_summary_tools(false);
}

#[test]
fn a_compaction_cannot_hide_an_allowed_effect_before_an_unanswerable_approval() {
    rejected_summary_tools(true);
}

/// A compaction that failed on its own is not sent again after the next
/// batch of the same turn, though the context is still past the threshold.
#[test]
fn a_failed_automatic_compaction_is_not_retried_in_the_same_turn() {
    let wire = "chat_completions";
    let replies = vec![
        reported(
            wire,
            &stream(wire, Some(json!([call(0, "work", "true")]))),
            100,
        ),
        // The summary asks for a tool: the compaction fails on its own.
        reported(
            wire,
            &stream(wire, Some(json!([call(0, "summary", "true")]))),
            100,
        ),
        reported(
            wire,
            &stream(wire, Some(json!([call(0, "more", "true")]))),
            100,
        ),
        answer(wire, "done"),
        // A surplus reply lets a second compaction finish, so it is counted
        // rather than waited for.
        answer(wire, "surplus"),
    ];
    let (tmp, peer) = fixture(replies, json!({"wire":wire,"compact_threshold":100}));
    let output = run(tmp.path(), "work");
    lh_testkit::succeeded(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.matches(r#""type":"compacted""#).count(),
        1,
        "{stdout}"
    );
    let requests = peer.stop();
    let summaries = (requests.iter())
        .filter(|request| sent(wire, request).last().unwrap().1 == COMPACT)
        .count();
    assert_eq!(summaries, 1);
    assert_eq!(requests.len(), 4);
}

#[test]
fn a_scripted_run_names_its_session_like_the_ui_does() {
    let wire = "chat_completions";
    let (tmp, peer) = fixture(vec![answer(wire, "done")], json!({}));
    let named = lh_testkit::output(lh(tmp.path()).args([
        "run",
        "--config",
        "config",
        "--session",
        "./session",
        "--prompt",
        "p",
        "--json",
        "--name",
        "parser",
    ]));
    lh_testkit::succeeded(&named);
    // The settings carry it.
    let name = || {
        let log = records(&tmp.path().join("session/conversation.jsonl"));
        let settings = log.iter().rev().find(|r| r["type"] == "settings");
        settings.unwrap()["name"].clone()
    };
    assert_eq!(name(), "parser");
    // A run that fails, at a changed endpoint not yet applied, keeps the name.
    let endpoint = format!("{}/elsewhere", peer.url);
    configure(
        tmp.path(),
        json!({"endpoint": endpoint, "model": "fixture"}),
    );
    let mismatched = lh_testkit::output(lh(tmp.path()).args([
        "run",
        "--config",
        "config",
        "--session",
        "./session",
        "--prompt",
        "p",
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
    let bad = lh_testkit::output(lh(tmp.path()).args([
        "run",
        "--config",
        "config",
        "--session",
        "./session",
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
    // turn opens it by its directory, the way `/new` does.
    let sessions = tmp.path().join("state/lh/sessions");
    lh_host::file::create_dir(&sessions).unwrap();
    let id = "a0cov4qv772CJn9K6RvxzA_ZATnaVtF-trHaYsTU_dY";
    let first = lh_testkit::output(lh(tmp.path()).args([
        "run",
        "--config",
        "config",
        "--session",
        sessions.join(id).to_str().unwrap(),
        "--prompt",
        "one",
        "--json",
    ]));
    lh_testkit::succeeded(&first);
    // A script resumes it by id, as the UI's `Resume:` line does.
    let output = lh_testkit::output(lh(tmp.path()).args([
        "run",
        "--config",
        "config",
        "--session",
        id,
        "--prompt",
        "two",
        "--json",
    ]));
    lh_testkit::succeeded(&output);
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
    let missing = lh_testkit::output(lh(tmp.path()).args([
        "run",
        "--config",
        "config",
        "--session",
        "nope",
        "--prompt",
        "x",
    ]));
    assert_eq!(missing.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.contains("UnknownSession") && stderr.contains("/nope"),
        "{stderr}"
    );
}

#[test]
fn a_session_id_is_found_as_typed_and_a_home_path_expands() {
    let wire = "chat_completions";
    let (tmp, peer) = fixture(
        vec![
            answer(wire, "first"),
            answer(wire, "second"),
            answer(wire, "third"),
            answer(wire, "fourth"),
        ],
        json!({}),
    );
    // A new session's id is 8 characters. The first run creates it by path.
    let sessions = tmp.path().join("state/lh/sessions");
    lh_host::file::create_dir(&sessions).unwrap();
    let id = "k7m2x9qd";
    let first = lh_testkit::output(lh(tmp.path()).args([
        "run",
        "--config",
        "config",
        "--session",
        sessions.join(id).to_str().unwrap(),
        "--prompt",
        "one",
        "--json",
    ]));
    lh_testkit::succeeded(&first);
    // The id as created finds it.
    let exact = lh_testkit::output(lh(tmp.path()).args([
        "run",
        "--config",
        "config",
        "--session",
        id,
        "--prompt",
        "two",
        "--json",
    ]));
    lh_testkit::succeeded(&exact);
    // Typed in capitals, the id still finds it: exactly first, then folded.
    let folded = lh_testkit::output(lh(tmp.path()).args([
        "run",
        "--config",
        "config",
        "--session",
        "K7M2X9QD",
        "--prompt",
        "three",
        "--json",
    ]));
    lh_testkit::succeeded(&folded);
    // A leading `~/` is the home directory, which lh sets to the test's dir.
    let home = lh_testkit::output(lh(tmp.path()).args([
        "run",
        "--config",
        "config",
        "--session",
        "~/s",
        "--prompt",
        "four",
        "--json",
    ]));
    lh_testkit::succeeded(&home);
    assert!(tmp.path().join("s/conversation.jsonl").is_file());
    let requests = peer.finish();
    assert_eq!(requests.len(), 4);
    // The folded id continued the first session's history.
    let second = sent(wire, &requests[2]);
    assert!(
        second
            .iter()
            .any(|(role, text)| role == "assistant" && text == "first"),
        "the folded id opened the first session"
    );
    // Without a HOME, `~/` is refused before anything is read or written.
    let mut no_home = lh(tmp.path());
    no_home.env_remove("HOME");
    let refused = lh_testkit::output(no_home.args([
        "run",
        "--config",
        "config",
        "--session",
        "~/t",
        "--prompt",
        "x",
    ]));
    assert_eq!(refused.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("HomeUnavailable"), "{stderr}");
    assert!(!tmp.path().join("t").exists(), "nothing was created");
}

#[test]
fn a_chat_only_turn_compacts_at_the_next_prompt_without_losing_it() {
    for wire in ["chat_completions", "openai_responses", "anthropic_messages"] {
        // No tool call at all: each reply ends its turn, so nothing but the
        // threshold can start a compaction.
        let replies = vec![
            reported(wire, &stream(wire, None), 100),
            answer(wire, "the summary"),
            answer(wire, "second answer"),
        ];
        let extra = json!({"wire":wire,"compact_threshold":100});
        let (tmp, peer) = fixture(replies, extra);
        let first = run(tmp.path(), "first");
        lh_testkit::succeeded(&first);
        assert_eq!(
            kinds(&first, "compacting"),
            0,
            "nothing to compact yet: {wire}"
        );
        // The first turn left the context at the threshold. The next prompt
        // compacts before it is recorded, then asks it against the summary.
        let second = run(tmp.path(), "second");
        lh_testkit::succeeded(&second);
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
            &("user".into(), COMPACT.into()),
            "{wire}"
        );
        let mut expected = sent(wire, &requests[0])[..1].to_vec();
        expected.push(("user".into(), COMPACT.into()));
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
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path().to_owned();
    let serving = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        lh_testkit::read_request(&mut socket);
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
        lh_testkit::advance(&dir, Duration::from_secs(2));
        let _ = socket.write_all(format!("{head}{body}").as_bytes());
    });
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":endpoint,"model":"fixture",
            "allow_http":true,"policy":allow()}),
    );
    let output = run_in(tmp.path());
    lh_testkit::succeeded(&output);
    lh_testkit::joined(serving);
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
    lh_testkit::succeeded(&output);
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

#[test]
fn a_text_run_prints_only_the_final_reply() {
    let progress = json!({"content":"looking first","tool_calls":[call(0, "one", "echo seen")]});
    let (tmp, peer) = fixture(
        vec![
            response(
                &(events(&[
                    json!({"choices":[{"index":0,"delta":progress,"finish_reason":"tool_calls"}]}),
                ]) + "data: [DONE]\n\n"),
            ),
            response(&chat(None)),
        ],
        json!({}),
    );
    let args = [
        "run",
        "--config",
        "config",
        "--session",
        "./s",
        "--prompt",
        "go",
    ];
    let output = lh_testkit::output(lh(tmp.path()).args(args));
    lh_testkit::succeeded(&output);
    // The reply that called a tool and the command's output are progress: the
    // log has them, stdout has the answer alone, and stderr nothing to act on.
    assert_eq!(String::from_utf8_lossy(&output.stdout), "finished\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("started") && !stderr.contains("seen"),
        "{stderr}"
    );
    assert!(
        fs::read_to_string(tmp.path().join("s/conversation.jsonl"))
            .unwrap()
            .contains("looking first")
    );
    assert_eq!(peer.finish().len(), 2);
}

#[test]
fn a_run_without_config_uses_the_default_one_or_says_how_to_make_it() {
    let tmp = lh_testkit::tempdir();
    let args = ["run", "--session", "./s", "--prompt", "go"];
    let output = lh_testkit::output(lh(tmp.path()).args(args));
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("create one with: lh init") && stderr.contains("MissingConfiguration"),
        "{stderr}"
    );
    assert!(!tmp.path().join("s").exists());
    let peer = Peer::start(vec![response(&chat(None))]);
    let config = json!({"version":1,"endpoint":peer.url,"model":"fixture","allow_http":true});
    fs::create_dir_all(tmp.path().join("config/lh")).unwrap();
    write(
        &tmp.path().join("config/lh/config.yaml"),
        lh_testkit::config(config),
    );
    let output = lh_testkit::output(lh(tmp.path()).args(args));
    lh_testkit::succeeded(&output);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "finished\n");
    let check = ["policy", "check", "shell", "pwd"];
    assert_eq!(
        lh_testkit::output(lh(tmp.path()).args(check)).status.code(),
        Some(4)
    );
    peer.finish();
}

/// Whether process `pid` is gone, waiting up to the hang bound for it.
fn gone(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    lh_testkit::until(|| unsafe { libc::kill(pid, 0) } != 0)
}

/// Write `dir/config`: profile `lead`, the default, may start `worker`
/// children, and each talks to its own peer. `lead` and `worker` add fields
/// to each profile.
fn team(dir: &Path, (lead, worker): (&Peer, &Peer), (more, extra): (Value, Value)) {
    // A team's commands run through the POSIX shell, as `configure` says.
    let mut config = json!({"default":"lead","allow_http":true,
        "policy":{"shell":"allow","agent":"allow"},
        "profiles":{
            "lead":{"endpoint":lead.url,"model":"lead-model","agents":["worker"],
                "environment":["/bin/sh","-c"]},
            "worker":{"endpoint":worker.url,"model":"worker-model",
                "environment":["/bin/sh","-c"]}}});
    for (profile, fields) in [("lead", more), ("worker", extra)] {
        for (key, value) in fields.as_object().unwrap() {
            config["profiles"][profile][key] = value.clone();
        }
    }
    write(&dir.join("config"), config);
}
/// An `agent` call.
fn agent(index: usize, id: &str, arguments: Value) -> Value {
    tool_call(index, id, "agent", arguments)
}
/// A command that runs until `dir/go` exists.
fn hold(dir: &Path) -> String {
    let go = dir.join("go");
    format!("sh -c 'until [ -e {} ]; do sleep 0.01; done'", go.display())
}
/// Wait, up to the hang bound, until `done`.
fn until(what: &str, done: impl Fn() -> bool) {
    assert!(lh_testkit::until(done), "{what} never came");
}
/// `lh run` of one prompt in `dir`, started and left running.
fn spawned(dir: &Path, prompt: &str) -> std::process::Child {
    (lh(dir).args(turn("config", "./session", prompt)))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn a_child_runs_with_its_own_profile_and_policy_and_wait_gives_its_answer() {
    let tmp = lh_testkit::tempdir();
    let start = json!({"name":"w","profile":"worker","prompt":"look"});
    let lead = Peer::start(vec![
        response(&chat(Some(json!([
            agent(0, "send", start),
            agent(1, "wait", json!({"wait":["w"]})),
        ])))),
        response(&chat(None)),
    ]);
    let worker = Peer::start(vec![
        response(&chat(Some(json!([call(0, "pwd", "pwd")])))),
        response(&chat(None)),
    ]);
    // A hidden profile still starts as a child.
    let deny = json!({"policy":{"shell":"deny"},"hidden":true});
    team(tmp.path(), (&lead, &worker), (json!({}), deny));
    let output = run(tmp.path(), "delegate");
    lh_testkit::succeeded(&output);
    let (lead, worker) = (lead.finish(), worker.finish());
    assert_eq!(body(&lead[0])["model"], "lead-model");
    assert_eq!(body(&worker[0])["model"], "worker-model");
    assert!(declared(&lead[0]).contains(&"agent".to_owned()));
    // The worker may start no children, and its own rule denies the
    // command the lead's rules allow.
    assert!(!declared(&worker[0]).contains(&"agent".to_owned()));
    let denied = tool_result(&worker[1], "pwd");
    assert!(denied.starts_with("not run: denied by policy"), "{denied}");
    let sent = tool_result(&lead[1], "send");
    assert!(sent.contains("w (worker) is on it"), "{sent}");
    let answer = tool_result(&lead[1], "wait");
    assert!(answer.contains("w (worker): done · 1 turn"), "{answer}");
    assert!(answer.contains("finished"), "{answer}");
    // The parent logs whom it sent; the child keeps its own session.
    let log = records(&tmp.path().join("session/conversation.jsonl"));
    let child = json!({"type":"child","name":"w","profile":"worker"});
    assert!(log.contains(&child), "{log:?}");
    let child = records(&tmp.path().join("session/agents/w/conversation.jsonl"));
    let settings = child.iter().find(|record| record["type"] == "settings");
    assert_eq!(settings.unwrap()["profile"], "worker");
}

#[test]
fn a_wait_returns_when_one_child_is_done_and_leaves_the_rest_running() {
    let tmp = lh_testkit::tempdir();
    let lead = Peer::start(vec![
        response(&chat(Some(json!([
            agent(
                0,
                "start-a",
                json!({"name":"a","profile":"a","prompt":"look"})
            ),
            agent(
                1,
                "start-b",
                json!({"name":"b","profile":"b","prompt":"look too"})
            ),
            agent(2, "wait", json!({"wait":["a","b"]})),
        ])))),
        // What the model does with the answer: it acts on `a` and stops `b`.
        response(&chat(Some(json!([agent(
            0,
            "stop-b",
            json!({"name":"b","stop":true})
        )])))),
        response(&chat(None)),
    ]);
    let first = Peer::start(vec![
        response(&chat(Some(json!([call(0, "go", "true")])))),
        response(&chat(None)),
    ]);
    // The second child holds until a file that never comes, so it still runs
    // when its sibling is done.
    let second = Peer::start(vec![
        response(&chat(Some(json!([call(0, "hold", &hold(tmp.path()))])))),
        response(&chat(None)),
    ]);
    write(
        &tmp.path().join("config"),
        json!({
            "default": "lead",
            "allow_http": true,
            "policy": {"shell": "allow", "agent": "allow"},
            "profiles": {
                "lead": {"endpoint": lead.url, "model": "lead-model",
                    "agents": ["a", "b"], "environment": ["/bin/sh", "-c"]},
                "a": {"endpoint": first.url, "model": "a-model",
                    "environment": ["/bin/sh", "-c"]},
                "b": {"endpoint": second.url, "model": "b-model",
                    "environment": ["/bin/sh", "-c"]},
            }
        }),
    );
    let output = run(tmp.path(), "delegate");
    lh_testkit::succeeded(&output);
    let lead = lead.finish();
    // The result carries the exit line first, then what the wait says.
    let answer = tool_result(&lead[1], "wait");
    // The wait ended on the child that finished, and said which one still
    // runs and how to wait for it again.
    assert!(
        answer.contains("a is done; the others still run"),
        "{answer}"
    );
    assert!(answer.contains("{\"wait\": [\"b\"]}"), "{answer}");
    assert!(answer.contains("a (a): done"), "{answer}");
    assert!(answer.contains("b (b): running"), "{answer}");
    // The model chose to act: it stopped the child it did not need.
    assert!(tool_result(&lead[2], "stop-b").contains("b stopped"));
    first.finish();
    second.stop();
}

#[test]
fn new_children_inherit_the_parent_environment_and_existing_children_keep_their_own() {
    if !has_probe_shell() {
        return;
    }
    let tmp = lh_testkit::tempdir();
    let send = |name: &str, prompt: &str, id: &str| {
        json!([
            agent(
                0,
                &format!("send-{id}"),
                json!({"name":name,"profile":"worker","prompt":prompt})
            ),
            agent(1, &format!("wait-{id}"), json!({"wait":[name]})),
        ])
    };
    let lead = Peer::start(vec![
        response(&chat(Some(send("w", "first child turn", "first")))),
        response(&chat(None)),
        response(&chat(Some(send("w", "existing child turn", "existing")))),
        response(&chat(Some(send("fresh", "new child turn", "fresh")))),
        response(&chat(None)),
    ]);
    let worker = Peer::start(
        ["first", "existing", "fresh"]
            .into_iter()
            .flat_map(|id| {
                [
                    response(&chat(Some(json!([call(0, id, "probe")])))),
                    response(&chat(None)),
                ]
            })
            .collect(),
    );
    team(
        tmp.path(),
        (&lead, &worker),
        (
            json!({"api_key_command":"printf synthetic-lead"}),
            json!({"api_key_command":"printf synthetic-worker"}),
        ),
    );
    let config_path = tmp.path().join("config");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    let inherited = probe_environment("parent-saved");
    config["profiles"]["lead"]["environment"] = inherited.clone();
    write(&config_path, &config);
    lh_testkit::succeeded(&run(tmp.path(), "delegate first"));
    let parent_path = tmp.path().join("session/conversation.jsonl");
    let parent_before = fs::read(&parent_path).unwrap();
    let child_path = tmp.path().join("session/agents/w/conversation.jsonl");
    let first_child = records(&child_path)[0].clone();
    assert_eq!(first_child["environment"], inherited);
    let edited = edited_session_header(&fs::read(&child_path).unwrap(), |header| {
        header["environment"] = probe_environment("child-saved");
    });
    fs::write(&child_path, &edited).unwrap();
    for profile in ["lead", "worker"] {
        config["profiles"][profile]["environment"] = probe_environment(profile);
    }
    write(&config_path, config);
    lh_testkit::succeeded(&lh_testkit::output(
        lh(tmp.path())
            .args(turn(
                "config",
                "./session",
                "delegate after config and profile edits",
            ))
            .args(["--profile", "lead"]),
    ));
    assert!(fs::read(&parent_path).unwrap().starts_with(&parent_before));
    assert!(fs::read(&child_path).unwrap().starts_with(&edited));
    let existing = records(&child_path)[0].clone();
    assert_eq!(existing["environment"], probe_environment("child-saved"));
    let fresh = records(&tmp.path().join("session/agents/fresh/conversation.jsonl"));
    assert_eq!(fresh[0]["environment"], inherited);
    let lead = lead.stop();
    let worker = worker.stop();
    assert_eq!(lead.len(), 5);
    assert_eq!(worker.len(), 6);
    let here = tmp.path().canonicalize().unwrap();
    for (index, id, name) in [
        (1, "first", "parent-saved"),
        (3, "existing", "child-saved"),
        (5, "fresh", "parent-saved"),
    ] {
        let expected = probe_output(name, &here, "probe");
        assert_eq!(
            tool_result(&worker[index], id),
            format!("exit 0\n\n{expected}")
        );
        assert!(worker[index].head.contains("Bearer synthetic-worker"));
    }
    assert!(tool_result(&lead[3], "wait-existing").contains("w (worker): done"));
    assert!(tool_result(&lead[4], "wait-fresh").contains("fresh (worker): done"));
    assert_prefix_stable("chat_completions", &lead);
    assert_prefix_stable("chat_completions", &worker[..4]);
    assert_prefix_stable("chat_completions", &worker[4..]);
}

#[test]
fn a_child_whose_endpoint_changed_does_not_start_until_applied() {
    let tmp = lh_testkit::tempdir();
    let start = json!({"name":"w","profile":"worker","prompt":"look"});
    let again = json!({"name":"w","profile":"worker","prompt":"again"});
    let lead = Peer::start(vec![
        response(&chat(Some(json!([
            agent(0, "send", start),
            agent(1, "wait", json!({"wait":["w"]})),
        ])))),
        response(&chat(None)),
        response(&chat(Some(json!([agent(0, "again", again)])))),
        response(&chat(None)),
    ]);
    let worker = Peer::start(vec![response(&chat(None))]);
    team(tmp.path(), (&lead, &worker), (json!({}), json!({})));
    lh_testkit::succeeded(&run(tmp.path(), "delegate"));
    // The worker's profile moves to another endpoint: its child keeps the
    // endpoint of its frame, so the message says it could not start.
    let moved = format!("{}/moved", worker.url);
    team(
        tmp.path(),
        (&lead, &worker),
        (json!({}), json!({"endpoint": moved})),
    );
    lh_testkit::succeeded(&run(tmp.path(), "again"));
    let lead = lead.finish();
    let sent = tool_result(&lead[3], "again");
    assert!(
        sent.contains("w could not start: EndpointChanged"),
        "{sent}"
    );
}

#[test]
fn a_final_answer_while_children_run_becomes_a_recorded_wait() {
    let tmp = lh_testkit::tempdir();
    let start = json!({"name":"w","profile":"worker","prompt":"look"});
    let lead = Peer::start(vec![
        response(&chat(Some(json!([agent(0, "send", start)])))),
        response(&chat(None)),
        response(&chat(None)),
    ]);
    let worker = Peer::start(vec![
        response(&chat(Some(json!([call(0, "hold", &hold(tmp.path()))])))),
        response(&chat(None)),
    ]);
    team(tmp.path(), (&lead, &worker), (json!({}), json!({})));
    let mut parent = spawned(tmp.path(), "delegate");
    let log = tmp.path().join("session/conversation.jsonl");
    until("the wait", || {
        fs::read_to_string(&log).is_ok_and(|log| log.contains("lh-wait-1"))
    });
    fs::write(tmp.path().join("go"), "").unwrap();
    assert_eq!(exited(&mut parent), Some(0));
    let calls: Vec<Value> = (records(&log).into_iter())
        .filter(|record| record["type"] == "message")
        .flat_map(|record| record["message"]["tool_calls"].as_array().cloned())
        .flatten()
        .collect();
    let wait = calls.iter().find(|call| call["id"] == "lh-wait-1").unwrap();
    assert_eq!(wait["function"]["arguments"], r#"{"wait":["w"]}"#);
    let lead = lead.finish();
    let answer = tool_result(&lead[2], "lh-wait-1");
    assert!(answer.contains("w (worker): done"), "{answer}");
    assert_eq!(worker.finish().len(), 2);
}

#[test]
fn automatic_compaction_keeps_a_live_child_outside_the_summary() {
    let tmp = lh_testkit::tempdir();
    let start = json!({"name":"w","profile":"worker","prompt":"look"});
    let lead = Peer::start(vec![
        reported(
            "chat_completions",
            &chat(Some(json!([agent(0, "send", start)]))),
            100,
        ),
        answer("chat_completions", "the summary"),
        reported("chat_completions", &chat(None), 1),
        reported("chat_completions", &chat(None), 1),
    ]);
    let worker = Peer::start(vec![
        response(&chat(Some(json!([call(0, "hold", &hold(tmp.path()))])))),
        response(&chat(None)),
    ]);
    team(
        tmp.path(),
        (&lead, &worker),
        (json!({"compact_threshold":100}), json!({})),
    );
    let mut parent = spawned(tmp.path(), "delegate");
    let log = tmp.path().join("session/conversation.jsonl");
    // Inspect when the parent needs its child's result, before releasing it.
    // Always release/reap it before asserting the compaction's ordering.
    let waiting =
        lh_testkit::until(|| fs::read_to_string(&log).is_ok_and(|s| s.contains("lh-wait-1")));
    let before = fs::read_to_string(&log).unwrap_or_default();
    fs::write(tmp.path().join("go"), "").unwrap();
    let exit = exited(&mut parent);
    assert!(waiting, "the parent never waited");
    assert_eq!(exit, Some(0));
    let before: Vec<Value> = before
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let edit = before
        .iter()
        .position(|r| r["type"] == "edit")
        .expect("summary finished without waiting for the child");
    let resume = before
        .iter()
        .position(|r| r["message"]["prompt"] == "resume")
        .unwrap();
    let wait = before
        .iter()
        .position(|r| r["message"]["tool_calls"][0]["id"] == "lh-wait-1")
        .unwrap();
    assert!(edit < resume && resume < wait);
    let lead = lead.finish();
    assert_eq!(lead.len(), 4);
    assert!(tool_result(&lead[3], "lh-wait-1").contains("w (worker): done"));
    assert_eq!(worker.finish().len(), 2);
}

#[test]
fn a_running_child_shows_status_stops_and_counts_toward_the_cap() {
    let tmp = lh_testkit::tempdir();
    let started = tmp.path().join("started");
    let command = format!("sh -c 'touch {}; exec sleep 60'", started.display());
    let first = json!({"name":"a","profile":"worker","prompt":"look"});
    let second = json!({"name":"b","profile":"worker","prompt":"look too"});
    let replies = [
        chat(Some(json!([
            agent(0, "a", first),
            agent(1, "b", second),
            agent(2, "status", json!({"wait":["a"],"timeout":0})),
        ]))),
        chat(Some(json!([
            agent(0, "stop", json!({"name":"a","stop":true})),
            agent(1, "again", json!({"name":"a","stop":true})),
            agent(2, "after", json!({"wait":[],"timeout":0})),
        ]))),
        chat(None),
    ];
    let lead = Peer::serve(3, move |n, stream| {
        // The lead stops the child only once its command runs.
        if n == 1 {
            until("the command", || started.exists());
        }
        use std::io::Write;
        let _ = stream.write_all(&response(&replies[n]));
    });
    let worker = Peer::start(vec![response(&chat(Some(json!([call(
        0, "sleep", &command
    )]))))]);
    let cap = json!({"max_running_agents":1});
    team(tmp.path(), (&lead, &worker), (cap, json!({})));
    let output = run(tmp.path(), "delegate");
    lh_testkit::succeeded(&output);
    let lead = lead.finish();
    let refused = tool_result(&lead[1], "b");
    assert!(
        refused.contains("1 child already running, the most this profile allows"),
        "{refused}"
    );
    let status = tool_result(&lead[1], "status");
    assert!(status.contains("a (worker): running"), "{status}");
    assert!(tool_result(&lead[2], "stop").contains("a stopped"));
    let again = tool_result(&lead[2], "again");
    assert!(again.contains("a is idle: nothing to stop"), "{again}");
    let after = tool_result(&lead[2], "after");
    assert!(after.contains("a (worker): stopped · 1 turn"), "{after}");
    let child = records(&tmp.path().join("session/agents/a/conversation.jsonl"));
    assert_eq!(child.last().unwrap()["error"], "Cancelled");
    assert!(!tmp.path().join("session/agents/b").exists());
    assert_eq!(worker.finish().len(), 1);
}

#[test]
fn a_run_exits_4_when_a_child_needs_an_approval() {
    let tmp = lh_testkit::tempdir();
    let start = json!({"name":"w","profile":"worker","prompt":"look"});
    let lead = Peer::start(vec![
        response(&chat(Some(json!([
            agent(0, "send", start),
            agent(1, "wait", json!({"wait":["w"]})),
        ])))),
        response(&chat(None)),
    ]);
    let worker = Peer::start(vec![response(&chat(Some(json!([call(0, "pwd", "pwd")]))))]);
    // The worker's rules are empty, so its command asks.
    team(
        tmp.path(),
        (&lead, &worker),
        (json!({}), json!({"policy":{}})),
    );
    let output = run(tmp.path(), "delegate");
    assert_eq!(output.status.code(), Some(4));
    let answer = tool_result(&lead.finish()[1], "wait");
    // A session given by path names its child by path, which reopens it.
    let reopen = format!(
        "`lh --session {}`",
        tmp.path().join("session/agents/w").display()
    );
    assert!(
        answer.contains(&format!(
            "w (worker): needs approval: the user can give it in {reopen}"
        )),
        "{answer}"
    );
    let child = records(&tmp.path().join("session/agents/w/conversation.jsonl"));
    assert_eq!(child.last().unwrap()["outcome"], "approval_required");
    assert_eq!(worker.finish().len(), 1);
}

#[test]
fn a_run_that_needs_an_approval_lets_its_children_finish() {
    let tmp = lh_testkit::tempdir();
    let start = json!({"name":"w","profile":"worker","prompt":"look"});
    let lead = Peer::start(vec![
        response(&chat(Some(json!([agent(0, "send", start)])))),
        response(&chat(Some(json!([call(0, "pwd", "pwd")])))),
    ]);
    let worker = Peer::start(vec![
        response(&chat(Some(json!([call(0, "hold", &hold(tmp.path()))])))),
        response(&chat(None)),
    ]);
    // The lead may start children, but its own command asks.
    let lead_policy = json!({"policy":{"agent":"allow"}});
    team(tmp.path(), (&lead, &worker), (lead_policy, json!({})));
    let mut parent = spawned(tmp.path(), "delegate");
    let log = tmp.path().join("session/conversation.jsonl");
    until("the ask", || {
        fs::read_to_string(&log).is_ok_and(|log| {
            (log.lines()).any(|line| line.contains(r#""type":"policy""#) && line.contains("pwd"))
        })
    });
    // The lead stopped for its approval, but waits for the child, which
    // finishes once let go: its `completed` below is the proof.
    assert_eq!(parent.try_wait().unwrap(), None);
    fs::write(tmp.path().join("go"), "").unwrap();
    assert_eq!(exited(&mut parent), Some(4));
    let child = records(&tmp.path().join("session/agents/w/conversation.jsonl"));
    assert_eq!(child.last().unwrap()["outcome"], "completed");
    assert_eq!(worker.finish().len(), 2);
    assert_eq!(lead.finish().len(), 2);
}

#[test]
fn a_hangup_detaches_until_a_terminal_cancels_the_parent_and_its_children() {
    stopped_by(libc::SIGHUP);
}

#[test]
fn an_interrupt_stops_the_parent_and_its_children() {
    stopped_by(libc::SIGINT);
}

/// An interrupt cancels the linked tree; a hangup only detaches the caller.
/// After an explicit cancellation, neither the command nor either turn survives.
fn stopped_by(signal: libc::c_int) {
    let tmp = lh_testkit::tempdir();
    let start = json!({"name":"w","profile":"worker","prompt":"look"});
    let lead = Peer::start(vec![response(&chat(Some(json!([
        agent(0, "send", start),
        agent(1, "wait", json!({"wait":["w"]})),
    ]))))]);
    let wait = "sh -c 'printf $$ > grandchild; exec sleep 60'";
    let worker = Peer::start(vec![response(&chat(Some(json!([call(0, "wait", wait)]))))]);
    team(tmp.path(), (&lead, &worker), (json!({}), json!({})));
    let mut parent = RunningScript {
        child: spawned(tmp.path(), "delegate"),
        root: tmp.path().into(),
    };
    let mut pid = None;
    let started = lh_testkit::until(|| {
        let text = fs::read_to_string(tmp.path().join("grandchild")).unwrap_or_default();
        pid = text.parse::<libc::pid_t>().ok();
        pid.is_some()
    });
    assert!(started, "the grandchild never started");
    let pid = pid.unwrap();
    // A closed terminal or killed tmux pane hangs up; Ctrl-C interrupts.
    // SAFETY: the test owns this exact unreaped child PID.
    let sent = unsafe { libc::kill(parent.child.id() as libc::pid_t, signal) };
    assert_eq!(sent, 0);
    assert_eq!(exited(&mut parent.child), Some(130));
    if signal == libc::SIGHUP {
        // The caller exited, but its accepted tree must still be live and
        // pending. HUP is neither permission nor cancellation.
        // SAFETY: signal 0 only probes the command PID reported by this fixture.
        let alive = unsafe { libc::kill(pid, 0) };
        assert_eq!(alive, 0, "hangup stopped accepted work");
        for log in ["session", "session/agents/w"] {
            let active = records(&tmp.path().join(log).join("conversation.jsonl"));
            assert!(
                active.iter().any(|record| record["type"] == "started"),
                "{log}"
            );
            assert!(
                !active.iter().any(|record| record["type"] == "done"),
                "hangup ended {log}"
            );
        }
        let config = tmp.path().join("config");
        let session = tmp.path().join("session");
        let mut terminal = crate::tui::Pty::start(
            tmp.path(),
            &[
                "--config",
                config.to_str().unwrap(),
                "--session",
                session.to_str().unwrap(),
            ],
        );
        // The child's own row, with what it does and how long: the parent
        // shows no request of its own while it waits.
        terminal.until("w · tooling · ");
        // A child wait is busy but has no model request/activity row.
        // SAFETY: signal 0 only probes the same fixture command, after the
        // new real view has attached to this exact still-running session.
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
        terminal.send(b"\x03");
        terminal.until("cancelled · ");
        terminal.idle();
        terminal.quit();
    }
    assert!(gone(pid), "the grandchild's command outlived the tree");
    // Each log ends its turn.
    for log in ["session", "session/agents/w"] {
        let last = records(&tmp.path().join(log).join("conversation.jsonl")).pop();
        let last = last.unwrap();
        assert_eq!(
            (last["type"].as_str(), last["error"].as_str()),
            (Some("done"), Some("Cancelled")),
            "{log}"
        );
    }
    assert_eq!(lead.finish().len(), 1);
    assert_eq!(worker.finish().len(), 1);
}

#[test]
fn a_child_keeps_its_name_and_profile() {
    let tmp = lh_testkit::tempdir();
    let start = json!({"name":"w","profile":"worker","prompt":"look"});
    let lead = Peer::start(vec![
        response(&chat(Some(json!([
            agent(0, "send", start),
            agent(1, "wait", json!({"wait":["w"]})),
        ])))),
        response(&chat(None)),
        response(&chat(Some(json!([
            agent(0, "W", json!({"name":"W","profile":"worker","prompt":"x"})),
            agent(
                1,
                "wrong",
                json!({"name":"w","profile":"lead","prompt":"x"})
            ),
            agent(2, "again", json!({"name":"w","prompt":"again"})),
            agent(3, "wait2", json!({"wait":["w"]})),
        ])))),
        response(&chat(None)),
    ]);
    let worker = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    team(tmp.path(), (&lead, &worker), (json!({}), json!({})));
    lh_testkit::succeeded(&run(tmp.path(), "delegate"));
    let again = lh_testkit::output(lh(tmp.path()).args(turn("config", "./session", "more")));
    lh_testkit::succeeded(&again);
    let (lead, worker) = (lead.finish(), worker.finish());
    let other_case = tool_result(&lead[3], "W");
    assert!(
        other_case.contains("differs only in case from w: use w"),
        "{other_case}"
    );
    let other_profile = tool_result(&lead[3], "wrong");
    assert!(
        other_profile.contains("w runs profile \"worker\": leave profile out"),
        "{other_profile}"
    );
    let sent = tool_result(&lead[3], "again");
    assert!(sent.contains("w (worker) is on it"), "{sent}");
    let answer = tool_result(&lead[3], "wait2");
    assert!(answer.contains("w (worker): done · 2 turns"), "{answer}");
    // Only `w` was started: each message logs it under its own name.
    let log = records(&tmp.path().join("session/conversation.jsonl"));
    let children: Vec<&Value> = log.iter().filter(|r| r["type"] == "child").collect();
    assert_eq!(children.len(), 2, "{children:?}");
    assert!(
        children
            .iter()
            .all(|r| r["name"] == "w" && r["profile"] == "worker")
    );
    assert_eq!(worker.len(), 2);
}

#[test]
fn a_child_never_sees_its_own_key_or_the_parents() {
    let tmp = lh_testkit::tempdir();
    let start = json!({"name":"w","profile":"worker","prompt":"look"});
    let lead = Peer::start(vec![
        response(&chat(Some(json!([
            agent(0, "send", start),
            agent(1, "wait", json!({"wait":["w"]})),
        ])))),
        response(&chat(None)),
    ]);
    let worker = Peer::start(vec![
        response(&chat(Some(json!([call(0, "env", "sh -c 'env'")])))),
        response(&chat(None)),
    ]);
    let lead_key = json!({"api_key_command":"printenv LEAD_SYNTHETIC_KEY"});
    let worker_key = json!({"api_key_command":"printenv WORKER_SYNTHETIC_KEY","policy":allow()});
    team(tmp.path(), (&lead, &worker), (lead_key, worker_key));
    let output = lh_testkit::output(
        lh(tmp.path())
            .env("LEAD_SYNTHETIC_KEY", "synthetic-lead-key")
            .env("WORKER_SYNTHETIC_KEY", "synthetic-worker-key")
            .args(turn("config", "./session", "delegate")),
    );
    lh_testkit::succeeded(&output);
    let (lead, worker) = (lead.finish(), worker.finish());
    // Each profile's requests carry its own key.
    assert!(lead[0].head.contains("Bearer synthetic-lead-key"));
    assert!(worker[0].head.contains("Bearer synthetic-worker-key"));
    // The child's command sees neither key.
    let env = tool_result(&worker[1], "env");
    assert!(env.starts_with("exit 0"), "{env}");
    // Without the rest: it holds the environment of whoever runs the tests.
    for key in ["synthetic-lead-key", "synthetic-worker-key"] {
        assert!(!env.contains(key), "{key} reached the child's command");
    }
}

/// The fake MCP server, when a test runs this binary as one.
#[test]
fn mcp_server() {
    lh_testkit::mcp_server();
}
/// A chat completions call to `tool` with `arguments`.
fn tool_call(index: usize, id: &str, tool: &str, arguments: Value) -> Value {
    let arguments = arguments.to_string();
    json!({"index":index,"id":id,"type":"function","function":{"name":tool,"arguments":arguments}})
}
/// The names of the tools a request declares.
fn declared(captured: &lh_testkit::Captured) -> Vec<String> {
    let body = body(captured);
    let tools = body["tools"].as_array().unwrap().iter();
    let name = |tool: &Value| tool.get("function").unwrap_or(tool)["name"].to_string();
    tools
        .map(|tool| name(tool).trim_matches('"').to_owned())
        .collect()
}
/// The messages or items a request sends; on Claude, each message's blocks.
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
/// What the tool result for call `id` in a request says.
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

#[test]
fn mcp_lists_and_describes_freely_and_every_call_asks() {
    for wire in ["chat_completions", "openai_responses", "anthropic_messages"] {
        let tmp = lh_testkit::tempdir();
        let log = tmp.path().join("mcp.log");
        let clock = lh_testkit::clock(tmp.path());
        let command = lh_testkit::mcp_command("agent::mcp_server", &log, &clock, "2025-06-18");
        let mcp = |index, id, arguments| tool_call(index, id, "mcp", arguments);
        let first = json!([
            mcp(0, "list", json!({"server":"fake","output":"tools"})),
            tool_call(1, "read", "shell", json!({"command":"cat","input":"tools"})),
            mcp(2, "describe", json!({"server":"fake","tool":"echo"})),
            mcp(3, "server", json!({"server":"other"})),
            mcp(4, "tool", json!({"server":"fake","tool":"none"})),
        ]);
        let echo = json!({"server":"fake","tool":"echo","arguments":{"text":"hi"}});
        let second = json!([mcp(0, "call", echo)]);
        let gone = json!([mcp(0, "gone", json!({"server":"fake"}))]);
        let peer = Peer::start(vec![
            response(&stream(wire, Some(first))),
            response(&stream(wire, None)),
            response(&stream(wire, Some(second))),
            response(&stream(wire, Some(gone))),
            response(&stream(wire, None)),
            response(&stream(wire, None)),
        ]);
        // Allowing every command allows no MCP call.
        let mut config = json!({"version":1,"endpoint":peer.url,"model":"fixture","wire":wire,
            "allow_http":true,"policy":{"shell":"allow"},"mcp":["fake"],
            "mcp_servers":{"fake":{"command":command}}});
        configure(tmp.path(), config.clone());
        lh_testkit::succeeded(&run(tmp.path(), "first"));
        let output = run(tmp.path(), "second");
        assert_eq!(
            output.status.code(),
            Some(4),
            "{wire}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        // The call was asked, not run.
        let session = tmp.path().join("session");
        let logged = fs::read_to_string(session.join("conversation.jsonl")).unwrap();
        assert!(
            logged.contains(r#""reason":"approval_required""#),
            "{wire}: {logged}"
        );
        assert!(
            logged.contains(r#""mcp":{"server":"fake","tool":"echo","arguments":{"text":"hi"}}"#),
            "{wire}: {logged}"
        );
        let seen = fs::read_to_string(&log).unwrap();
        assert!(seen.contains(r#""method":"tools/list""#), "{wire}: {seen}");
        assert!(!seen.contains(r#""method":"tools/call""#), "{wire}: {seen}");
        assert!(session.join("mcp-fake.log").exists(), "{wire}");

        // Without servers, the tool stays declared for the session that
        // called it, and a call says none is available; a new session
        // lacks it.
        let config = config.as_object_mut().unwrap();
        config.remove("mcp");
        config.remove("mcp_servers");
        configure(tmp.path(), Value::Object(config.clone()));
        lh_testkit::succeeded(&run(tmp.path(), "third"));
        lh_testkit::succeeded(&lh_testkit::output(
            lh(tmp.path()).args(turn("config", "./other", "fourth")),
        ));
        let requests = peer.finish();
        assert_eq!(requests.len(), 6, "{wire}");
        assert_eq!(declared(&requests[0]), ["shell", "mcp"], "{wire}");
        let listed = "echo: Gives its arguments back.\nfail: Fails.\nstructured\n\
            parts: Parts other than text.\ncrash: Exits.\nslow: Never answers.\nping: Asks lh.\nenv: Gives its environment.\n";
        let result = |id| tool_result(&requests[1], id);
        assert!(
            result("list").starts_with("exit 0\noutput saved as \"tools\""),
            "{wire}: {}",
            result("list")
        );
        assert_eq!(result("read"), format!("exit 0\n\n{listed}"), "{wire}");
        assert!(
            result("describe").contains("Second line.\n\ninputSchema: {"),
            "{wire}: {}",
            result("describe")
        );
        assert_eq!(
            result("server"),
            r#"not run: unknown server "other"; the servers are fake"#,
            "{wire}"
        );
        assert_eq!(
            result("tool"),
            r#"not run: server "fake" has no tool "none"; list them with {"server":"fake"}"#,
            "{wire}"
        );
        // The tools are the session's frame until applied; the servers a
        // call reaches are the config's now.
        assert_eq!(
            body(&requests[3])["tools"],
            body(&requests[0])["tools"],
            "{wire}"
        );
        assert_eq!(
            tool_result(&requests[4], "gone"),
            r#"not run: unknown server "fake"; none is available now"#,
            "{wire}"
        );
        assert_eq!(declared(&requests[5]), ["shell"], "{wire}");
    }
}

#[test]
fn mcp_shows_only_the_profiles_tools_and_runs_what_the_server_allows() {
    let tmp = lh_testkit::tempdir();
    let log = tmp.path().join("mcp.log");
    let clock = lh_testkit::clock(tmp.path());
    let command = lh_testkit::mcp_command("agent::mcp_server", &log, &clock, "2025-06-18");
    let mcp = |index, id, arguments| tool_call(index, id, "mcp", arguments);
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
    let peer = Peer::start(vec![
        response(&chat(Some(first))),
        response(&chat(Some(asks))),
        response(&chat(Some(second))),
        response(&chat(None)),
    ]);
    // Shell rules never reach MCP: allowing every command allows no call.
    let server = json!({"command":command,"env":["LINEAR_API_KEY","KEY_HOLDER"]});
    let policy = json!({"shell":"allow","mcp":{"fake (echo|env)":"allow"}});
    let mut config = json!({"version":1,"endpoint":peer.url,"model":"fixture",
        "allow_http":true,"policy":policy,"api_key_command":"printf turn-synthetic",
        "mcp":["fake e*","fake fail","fake structured"],"mcp_servers":{"fake":server}});
    configure(tmp.path(), config.clone());
    let lh = || {
        let mut command = lh(tmp.path());
        command
            .env("OPENAI_API_KEY", "sk-synthetic")
            .env("LINEAR_API_KEY", "lin-synthetic")
            .env("KEY_HOLDER", "turn-synthetic");
        command
    };
    let output = lh_testkit::output(lh().args(turn("config", "./session", "first")));
    assert_eq!(
        output.status.code(),
        Some(4),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The allowed calls ran; the others asked, and the hidden one never
    // reached the server.
    let session = tmp.path().join("session");
    let policies: Vec<_> = (lh_testkit::records(&session.join("conversation.jsonl")).into_iter())
        .filter(|record| record["type"] == "policy")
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
    let calls: Vec<_> = (lh_testkit::records(&log).into_iter())
        .filter(|message| message["method"] == "tools/call")
        .map(|message| message["params"]["name"].clone())
        .collect();
    assert_eq!(calls, [json!("echo"), json!("env")]);

    // The profile shows every tool now, and the policy allows them all.
    config["mcp"] = json!(["fake"]);
    config["policy"]["mcp"] = json!("allow");
    configure(tmp.path(), config);
    lh_testkit::succeeded(&lh_testkit::output(lh().args(turn(
        "config",
        "./session",
        "second",
    ))));
    let requests = peer.finish();
    assert_eq!(requests.len(), 4);
    let result = |id| tool_result(&requests[1], id);
    let listed = "echo: Gives its arguments back.\nfail: Fails.\nstructured\n\
        env: Gives its environment.\n";
    assert!(result("list").ends_with(listed), "{}", result("list"));
    // A hidden tool reads as one that does not exist.
    let none = |tool: &str| {
        format!(
            r#"not run: server "fake" has no tool "{tool}"; list them with {{"server":"fake"}}"#
        )
    };
    assert_eq!(result("describe"), none("ping"));
    assert_eq!(result("hidden"), none("crash"));
    assert_eq!(result("none"), none("none"));
    assert!(result("echo").starts_with("exit 0\n"), "{}", result("echo"));
    let fail = tool_result(&requests[2], "fail");
    assert!(fail.starts_with("not run"), "{fail}");
    // The server's environment: the commands' scrub without lh's own
    // variables, plus what `env` names, but never the turn's key.
    let env = result("env");
    let vars: Value = serde_json::from_str(&env[env.find('{').unwrap()..]).unwrap();
    assert_eq!(vars["LINEAR_API_KEY"], "lin-synthetic", "{vars}");
    assert_eq!(vars["HOME"], tmp.path().to_str().unwrap(), "{vars}");
    for name in [
        "OPENAI_API_KEY",
        "KEY_HOLDER",
        "LH_SESSION_DIR",
        "LH_CONFIG",
    ] {
        assert!(vars.get(name).is_none(), "{name}: {vars}");
    }
    assert!(!env.contains("turn-synthetic") && !env.contains("sk-synthetic"));
    assert!(
        tool_result(&requests[3], "again").starts_with("exit 1\n"),
        "{}",
        tool_result(&requests[3], "again")
    );
}

#[test]
fn mcp_tools_says_what_each_profile_does_with_each_tool() {
    let tmp = lh_testkit::tempdir();
    let log = tmp.path().join("mcp.log");
    let clock = lh_testkit::clock(tmp.path());
    // The server notes its environment as it starts.
    let seen = tmp.path().join("server-env");
    let note = format!("env > '{}'; exec \"$@\"", seen.display());
    let command = ["/bin/sh", "-c", &note, "sh"].map(String::from).into_iter();
    let command: Vec<_> = command
        .chain(lh_testkit::mcp_command(
            "agent::mcp_server",
            &log,
            &clock,
            "2025-06-18",
        ))
        .collect();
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
    write(&tmp.path().join("config"), config);
    let tools = |args: &[&str]| {
        lh_testkit::output(
            lh(tmp.path())
                .env("KEY_HOLDER", "synthetic-held")
                .args(["mcp", "tools", "--config", "config"])
                .args(args),
        )
    };
    let output = tools(&[]);
    lh_testkit::succeeded(&output);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "fake echo · a allow, b allow\n\
        fake fail · a hidden, b deny\n\
        fake structured · a program, b ask\n\
        fake parts · a hidden, b ask\n\
        fake crash · a hidden, b ask\n\
        fake slow · a hidden, b ask\n\
        fake ping · a hidden, b ask\n\
        fake env · a ask, b allow\n"
    );
    // As in a turn, the server gets the commands' variables, but not the
    // key, whatever holds it.
    let env = fs::read_to_string(&seen).unwrap();
    assert!(
        env.contains("PATH=") && !env.contains("synthetic-held"),
        "{env}"
    );
    assert_eq!(tools(&["fake"]).stdout, output.stdout);
    for name in ["nope", "idle"] {
        let output = tools(&[name]);
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("UnknownServer") && stderr.contains("servers: fake\n"),
            "{stderr}"
        );
    }
}

#[test]
fn policy_decides_the_whole_batch_before_any_effect() {
    // An `ask` no one can answer, after a call policy allows, stops the
    // batch before the allowed call runs. A denied MCP call never starts
    // its server, and neither does the unanswered one.
    for denied in [false, true] {
        let tmp = lh_testkit::tempdir();
        let log = tmp.path().join("mcp.log");
        let clock = lh_testkit::clock(tmp.path());
        let command = lh_testkit::mcp_command("agent::mcp_server", &log, &clock, "2025-06-18");
        let tool = if denied { "fail" } else { "echo" };
        let mcp = json!({"server":"fake","tool":tool,"arguments":{}});
        let calls = json!([
            call(0, "touch", "touch marker"),
            tool_call(1, "mcp", "mcp", mcp)
        ]);
        let mut replies = vec![response(&chat(Some(calls)))];
        if denied {
            replies.push(response(&chat(None)));
        }
        let peer = Peer::start(replies);
        configure(
            tmp.path(),
            json!({"version":1,"endpoint":peer.url,"model":"fixture","allow_http":true,
                "mcp":["fake"],"mcp_servers":{"fake":{"command":command}},
                "policy":{"shell":{"touch marker":"allow"},"mcp":{"fake fail":"deny"}}}),
        );
        let output = run(tmp.path(), "go");
        let code = if denied { 0 } else { 4 };
        assert_eq!(output.status.code(), Some(code), "denied {denied}");
        assert_eq!(tmp.path().join("marker").exists(), denied);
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
    let tmp = lh_testkit::tempdir();
    let log = tmp.path().join("mcp.log");
    let clock = lh_testkit::clock(tmp.path());
    let command = lh_testkit::mcp_command("agent::mcp_server", &log, &clock, "2025-06-18");
    let echo = json!({"server":"fake","tool":"echo","arguments":{},"timeout":30});
    let peer = Peer::start(vec![
        response(&chat(Some(json!([tool_call(0, "echo", "mcp", echo)])))),
        response(&chat(None)),
    ]);
    let server = json!({"command":command,"env":["LH_TEST_MCP_LIST_MS"]});
    configure(
        tmp.path(),
        json!({"version":1,"endpoint":peer.url,"model":"fixture","allow_http":true,
            "mcp":["fake"],"mcp_servers":{"fake":server},"policy":{"mcp":{"fake echo":"allow"}}}),
    );
    // Listing, to check the tool, takes 40 of the call's 30 seconds: 20
    // for each of its two pages.
    let mut lh = lh(tmp.path());
    lh.env("LH_TEST_MCP_LIST_MS", "20000");
    lh_testkit::succeeded(&lh_testkit::output(lh.args(turn(
        "config",
        "./session",
        "go",
    ))));
    let requests = peer.finish();
    let result = tool_result(&requests[1], "echo");
    // The limit passes during the second page or once it is in: the clock
    // moves before the page arrives, so either may be seen first.
    let listing = result.contains("did not list its tools within 30s");
    assert!(result.starts_with("timed out") || listing, "{result}");
    // So the call never went out.
    let seen = fs::read_to_string(&log).unwrap();
    assert!(seen.contains(r#""method":"tools/list""#), "{seen}");
    assert!(!seen.contains(r#""method":"tools/call""#), "{seen}");
}

/// Tracing never changes a wire request or a model-visible message.
#[test]
fn tracing_is_local_and_leaves_every_wire_request_unchanged() {
    for wire in ["chat_completions", "openai_responses", "anthropic_messages"] {
        let tmp = lh_testkit::tempdir();
        let peer = Peer::start((0..3).map(|_| response(&stream(wire, None))).collect());
        let mut frames = Vec::new();
        let mut messages = Vec::new();
        for (name, tracing) in [("omitted", None), ("off", Some(false)), ("on", Some(true))] {
            let mut config = json!({"endpoint":peer.url,"model":"fixture","wire":wire,
                "allow_http":true,"api_key_command":"printf synthetic-tracing-secret",
                "cost":{"input_usd_per_million":1.0,"output_usd_per_million":2.0,
                    "above":{"tokens":1000,"input_usd_per_million":3.0,"output_usd_per_million":4.0}}});
            if let Some(tracing) = tracing {
                config["tracing"] = tracing.into();
            }
            configure(tmp.path(), config);
            let session = "./session";
            let output = lh_testkit::output(lh(tmp.path()).args(turn(
                "config",
                session,
                "synthetic-private-prompt",
            )));
            lh_testkit::succeeded(&output);
            let log = records(&tmp.path().join("session/conversation.jsonl"));
            let traces: Vec<_> = log
                .iter()
                .filter(|record| record["type"] == "trace")
                .collect();
            assert_eq!(
                traces.len(),
                if tracing == Some(true) { 1 } else { 0 },
                "{wire}"
            );
            let done = log.iter().find(|record| record["type"] == "done").unwrap();
            assert_eq!(done.get("at_ms").is_some(), tracing == Some(true), "{wire}");
            let emitted_done = String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .find(|record| record["type"] == "done")
                .unwrap();
            assert_eq!(&emitted_done, done, "{wire}");
            if tracing == Some(true) {
                assert!(done["at_ms"].as_u64().is_some());
                assert_eq!(traces[0]["cost"]["above"]["tokens"], 1000);
                let metadata = serde_json::to_string(&traces).unwrap();
                for private in [
                    "synthetic-tracing-secret",
                    "synthetic-private-prompt",
                    &peer.url,
                    "fixture",
                    "api_key_command",
                ] {
                    assert!(!metadata.contains(private), "metadata leaked {private}");
                }
            }
            fs::rename(tmp.path().join("session"), tmp.path().join(name)).unwrap();
            frames.push(
                log.iter()
                    .find(|record| record["type"] == "frame")
                    .unwrap()
                    .clone(),
            );
            messages.push(
                log.iter()
                    .filter(|record| record["type"] == "message")
                    .cloned()
                    .collect::<Vec<_>>(),
            );
        }
        let requests = peer.finish();
        for index in 1..3 {
            assert_eq!(requests[0].body, requests[index].body, "{wire}");
            assert_eq!(frames[0], frames[index], "{wire}");
            assert_eq!(messages[0], messages[index], "{wire}");
        }
    }
}

#[test]
fn tracing_completion_time_excludes_preflight_from_the_recorded_wall_interval() {
    use std::io::Write;
    for enabled in [false, true] {
        let tmp = lh_testkit::tempdir();
        let dir = tmp.path().to_owned();
        let peer = Peer::serve(1, move |_, socket| {
            lh_testkit::advance(&dir, Duration::from_millis(700));
            socket.write_all(&response(&chat(None))).unwrap();
        });
        configure(
            tmp.path(),
            json!({"endpoint":peer.url,"model":"fixture","allow_http":true,"tracing":enabled,
                "api_key_command":"printf 5000 > \"$LH_CLOCK\"; printf synthetic-key"}),
        );
        lh_testkit::succeeded(&run(tmp.path(), "work"));
        peer.finish();
        let log = records(&tmp.path().join("session/conversation.jsonl"));
        let started = log
            .iter()
            .find(|record| record["type"] == "started")
            .unwrap();
        let done = log.iter().find(|record| record["type"] == "done").unwrap();
        assert_eq!(started["at_ms"], lh_host::clock::TEST_START_MS + 5000);
        assert_eq!(done["ms"], 5700, "duration still includes preflight");
        if enabled {
            assert_eq!(done["at_ms"], lh_host::clock::TEST_START_MS + 5700);
            assert_ne!(
                started["at_ms"].as_u64().unwrap() + done["ms"].as_u64().unwrap(),
                done["at_ms"].as_u64().unwrap(),
                "Started plus invocation duration is not the wall completion time"
            );
        } else {
            assert!(done.get("at_ms").is_none());
        }
    }
}

#[test]
fn tracing_can_toggle_on_resume_and_records_only_rates_for_the_logged_model() {
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start((0..4).map(|_| response(&chat(None))).collect());
    let mut previous = Vec::new();
    for (index, enabled) in [false, true, false, true].into_iter().enumerate() {
        configure(
            tmp.path(),
            json!({"endpoint":peer.url,"model":if index == 3 {"changed-model"} else {"fixture"},
            "allow_http":true,"tracing":enabled,
            "cost":{"input_usd_per_million":index + 1,"output_usd_per_million":2}}),
        );
        lh_testkit::succeeded(&run(tmp.path(), "continue"));
        let bytes = fs::read(tmp.path().join("session/conversation.jsonl")).unwrap();
        assert!(bytes.starts_with(&previous));
        previous = bytes;
    }
    peer.finish();
    let log = records(&tmp.path().join("session/conversation.jsonl"));
    let traces: Vec<_> = log
        .iter()
        .filter(|record| record["type"] == "trace")
        .collect();
    assert_eq!(traces.len(), 2);
    assert_eq!(traces[0]["cost"]["input_usd_per_million"], 2.0);
    assert!(
        traces[1]["cost"].is_null(),
        "do not assign the changed model's rates to the old frame"
    );
    assert!(traces[0]["origin"].is_null());
    let completion_times: Vec<_> = log
        .iter()
        .filter(|record| record["type"] == "done")
        .map(|record| record.get("at_ms").is_some())
        .collect();
    assert_eq!(completion_times, [false, true, false, true]);
}

#[test]
fn tracing_groups_retries_and_marks_compaction_requests() {
    let retry = b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        .to_vec();
    let (tmp, peer) = fixture(
        vec![
            retry,
            reported(
                "chat_completions",
                &chat(Some(json!([call(0, "trace-check", "printf result")]))),
                100,
            ),
            answer("chat_completions", "summary"),
            answer("chat_completions", "finished"),
        ],
        json!({"tracing":true,"compact_threshold":100}),
    );
    lh_testkit::succeeded(&run(tmp.path(), "work"));
    peer.finish();
    let log = records(&tmp.path().join("session/conversation.jsonl"));
    // Logical request groups and purpose already have durable evidence;
    // tracing adds no redundant per-attempt or per-request records.
    let attempts: Vec<_> = log
        .iter()
        .filter(|r| r["type"] == "attempt")
        .map(|r| r["attempt"].as_u64().unwrap())
        .collect();
    assert_eq!(attempts, [1, 2, 1, 1]);
    assert!(log.iter().any(|r| r["message"]["prompt"] == "compact"));
    assert_eq!(log.iter().filter(|r| r["type"] == "trace").count(), 1);
}

#[test]
fn child_tracing_is_independent_and_correlates_the_dispatch() {
    for parent_on in [false, true] {
        for child_on in [false, true] {
            let tmp = lh_testkit::tempdir();
            let lead = Peer::start(vec![
                response(&chat(Some(json!([
                    agent(
                        0,
                        "dispatch-1",
                        json!({"name":"w","profile":"worker","prompt":"look"})
                    ),
                    agent(1, "wait-1", json!({"wait":["w"]})),
                ])))),
                response(&chat(None)),
            ]);
            let worker = Peer::start(vec![response(&chat(None))]);
            team(
                tmp.path(),
                (&lead, &worker),
                (json!({"tracing":parent_on}), json!({"tracing":child_on})),
            );
            lh_testkit::succeeded(&run(tmp.path(), "delegate"));
            lead.finish();
            worker.finish();
            for (path, enabled) in [("session", parent_on), ("session/agents/w", child_on)] {
                let log = records(&tmp.path().join(path).join("conversation.jsonl"));
                let traces: Vec<_> = log.iter().filter(|r| r["type"] == "trace").collect();
                assert_eq!(!traces.is_empty(), enabled);
                let done = log.iter().find(|record| record["type"] == "done").unwrap();
                assert_eq!(done.get("at_ms").is_some(), enabled, "{path}");
                if enabled && path.ends_with("/w") {
                    let parent = fs::read(tmp.path().join("session/conversation.jsonl")).unwrap();
                    let mut parent_bytes = 0;
                    for line in parent.split_inclusive(|byte| *byte == b'\n') {
                        parent_bytes += line.len();
                        let record: Value = serde_json::from_slice(line).unwrap();
                        if record["type"] == "policy" && record["tool_call_id"] == "dispatch-1" {
                            break;
                        }
                    }
                    assert_eq!(
                        traces[0]["origin"],
                        json!({"turn":1,"tool_call_id":"dispatch-1","parent_bytes":parent_bytes})
                    );
                }
            }
        }
    }
}
