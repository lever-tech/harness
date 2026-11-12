use crate::lh;
use lh_testkit::{
    Peer, assert_prefix_stable, body, call, chat, events, exited, records, response, responses,
    stream, write,
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::Duration,
};

/// Further attempts per model call, which no config changes.
const RETRIES: usize = 1;
const WIRES: [&str; 3] = ["chat_completions", "openai_responses", "anthropic_messages"];

fn checkpoint(summary: &str) -> (String, String) {
    said(
        "assistant",
        &format!(
            "Checkpoint from earlier work. Continue the user's task using this summary and the verbatim messages that follow; do not summarize again.\n\n{summary}"
        ),
    )
}

fn turn<'a>(config: &'a str, session: &'a str, prompt: &'a str) -> [&'a str; 8] {
    let flags = ["run", "--config", config, "--session", session, "--prompt"];
    [
        flags[0], flags[1], flags[2], flags[3], flags[4], flags[5], prompt, "--json",
    ]
}
fn turned(dir: &Path, prompt: &str) -> Command {
    let mut command = lh(dir);
    command.args(turn("config", "./session", prompt));
    command
}
fn run(dir: &Path, prompt: &str) -> Output {
    lh_testkit::output(&mut turned(dir, prompt))
}
fn run_with(dir: &Path, prompt: &str, args: &[&str]) -> Output {
    lh_testkit::output(turned(dir, prompt).args(args))
}
fn read(dir: &Path, path: &str) -> Vec<u8> {
    fs::read(dir.join(path)).unwrap()
}
fn log_path(dir: &Path) -> PathBuf {
    dir.join("session/conversation.jsonl")
}
fn log(dir: &Path) -> Vec<Value> {
    records(&log_path(dir))
}
fn of_type<'a>(log: &'a [Value], kind: &str) -> Vec<&'a Value> {
    log.iter().filter(|r| r["type"] == kind).collect()
}
/// Each attempt's count of replies sent without their reasoning.
fn unsent(dir: &Path) -> Vec<u64> {
    let log = log(dir);
    let attempts = of_type(&log, "attempt").into_iter();
    attempts
        .map(|r| r["unsent_thinking"].as_u64().unwrap_or(0))
        .collect()
}
fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}
fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}
fn config_of(dir: &Path) -> Value {
    serde_json::from_slice(&read(dir, "config")).unwrap()
}
/// Claude needs a reply limit, so fixtures that set none get one. Commands run
/// through the POSIX shell, so these tests run on a machine without bash: the
/// shipped default, bash, is one test's subject, not every fixture's.
fn configure(dir: &Path, mut config: Value) {
    if config.get("retry_budget_s").is_none() {
        config["retry_budget_s"] = 1.into();
    }
    if config["wire"] == "anthropic_messages" && config.get("max_tokens").is_none() {
        config["max_tokens"] = 1024.into();
    }
    config
        .as_object_mut()
        .unwrap()
        .entry("shell")
        .or_insert(lh_testkit::sh());
    write(&dir.join("config"), lh_testkit::config(config));
}
const COMPACT: &str = include_str!("../../../host/src/prompts/compact.md");
/// A policy that lets the fixtures' commands run: one `sh -c` script in quotes,
/// or a plain command whose arguments do not chain, redirect, or expand.
fn allow() -> Value {
    // Commands may load a stored output: a rule sees it as `< "NAME"`.
    let commands = r#"sh -c '[^']*'|(pwd|printf|true|echo|sleep|cat|exit)( [^;&|<>$`()
]*)?( < "\w+")?"#;
    json!({"shell": {(commands): "allow"}})
}
/// A shell call that sends its stdout as a file.
fn view(index: usize, id: &str, command: &str) -> Value {
    tool_call(index, id, "shell", json!({"command":command,"view":true}))
}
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
        let mode = fs::metadata(dir.join("session"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
        // Tool-only and text replies both transition once, before accounting.
        let phases: Vec<_> = (stdout(&output).lines())
            .map(|line| serde_json::from_str::<Value>(line).unwrap()["type"].clone())
            .filter(|kind| {
                ["requested", "generating", "attempt"]
                    .map(Value::from)
                    .contains(kind)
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
        let instructions = include_str!("../../../config/src/prompts/instructions.md");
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
        assert_eq!(prompts(&dir.join("session")), 2);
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
        let session = dir.join("session");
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
#[test]
fn ask_deny_and_unanswerable_calls_never_execute() {
    for wire in WIRES {
        for mode in ["ask", "deny", "duplicate", "partial"] {
            let unsafe_call = "sh -c 'printf unsafe > marker'";
            let mut calls = json!([call(0, "one", unsafe_call), call(1, "two", unsafe_call)]);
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
            let (tmp, peer) = fixture(replies, json!({"wire":wire,"policy":policy}));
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
        }
    }
}
#[test]
fn calls_that_cannot_run_are_answered_and_the_turn_goes_on() {
    for wire in WIRES {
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
            r#"not run: unknown argument "dir"; the arguments are ["command", "timeout", "load", "store"]"#
        );
        assert_eq!(result("slow"), "timed out", "{wire}");
        assert_eq!(result("extra-15"), "exit 0", "{wire}");
        let invalid = (log(tmp.path()).iter())
            .filter(|r| r["message"]["result"]["reason"] == "invalid")
            .count();
        assert_eq!(invalid, 3, "{wire}");
    }
}
/// The decisions of a session's policy records, with their rules.
fn decisions(dir: &Path, session: &str) -> Vec<(Value, Value)> {
    let path = dir.join(session).join("conversation.jsonl");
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
        shell(1, "read", json!({"command":"cat","load":"list"})),
        shell(2, "missing", json!({"command":"cat","load":"nope"})),
        // A call that does not run still takes the name.
        shell(
            3,
            "invalid",
            json!({"command":"true","store":"list","timeout":0})
        ),
        shell(4, "gone", json!({"command":"cat","load":"list"})),
        shell(5, "number", json!({"command":"cat","load":"0"})),
        shell(6, "digits", json!({"command":"true","store":"12"})),
        shell(7, "kept", json!({"command":"printf kept","store":"kept"})),
    ]);
    let second = json!([shell(0, "resumed", json!({"command":"cat","load":"kept"}))]);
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
        r#"not run: nothing to load is named "nope""#
    );
    assert!(result(1, "invalid").starts_with("not run: timeout"));
    assert_eq!(
        result(1, "gone"),
        r#"not run: nothing to load is named "list""#
    );
    assert_eq!(result(1, "number"), "exit 0\n\nb\na\n");
    assert_eq!(
        result(1, "digits"),
        r#"not run: store must not be only digits: numbers already name outputs, not "12""#
    );
    assert_eq!(result(3, "resumed"), "exit 0\n\nkept");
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
        tool_call(2, "fed", "shell", json!({"command":"cat","load":"list"})),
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
    let echo = |load: &str| json!({"server":"fake","tool":"echo","load":load});
    let calls = json!([
        tool_call(
            0,
            "skill",
            "shell",
            json!({"command":"cat","load":"skills/greet/SKILL.md"})
        ),
        tool_call(
            1,
            "unmounted",
            "shell",
            json!({"command":"cat","load":"other/x"})
        ),
        tool_call(
            2,
            "absent",
            "shell",
            json!({"command":"cat","load":"skills/none"})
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
    ]);
    let peer = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
    // A rule sees what a call loads by name, never its contents.
    let policy = json!({"shell":"allow","mcp":{r#"fake echo < "[^"]*""#:"allow"}});
    configure(
        dir,
        json!({"endpoint":peer.url,"model":"fixture","allow_http":true,"policy":policy,
            "mounts":{"skills":"skills"},"mcp":["fake"],"mcp_servers":{"fake":{"command":command}}}),
    );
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
    assert_eq!(result("unmounted"), r#"not run: no mount is named "other""#);
    let absent = result("absent");
    assert!(
        absent.starts_with(r#"not run: load "skills/none" cannot be read: FileNotFound"#),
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
        r#"not run: load "skills/greet/SKILL.md" must hold the arguments as one JSON object"#
    );
    // Arguments are read whole, so at most an output's 16 MiB.
    assert_eq!(
        result("big"),
        r#"not run: load "skills/big.json" cannot be read: InputLimit"#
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
            "lh: InvalidYaml: unknown field `unknown`",
        ),
        (
            "environment",
            json!(["/bin/sh", "-c"]),
            "lh: InvalidYaml: unknown field `environment`",
        ),
        ("shell", json!(" "), "lh: InvalidConfig"),
        // The command runs, but a session cannot start with what it prints.
        ("shell", json!("exit 3"), "lh: ShellFailed"),
        (
            "shell",
            lh_testkit::shell(&json!(["./sh", "-c"])),
            "lh: InvalidArgv",
        ),
    ] {
        let mut config = json!({"endpoint":"http://127.0.0.1:1","model":"fixture"});
        config[field] = value;
        configure(dir, config);
        let result = run(dir, "x");
        assert_eq!(result.status.code(), Some(1), "{field}");
        assert!(!dir.join("session").exists());
        let stderr = stderr(&result);
        assert!(stderr.starts_with(expected), "{stderr}");
        if field != "unknown" {
            continue;
        }
        let done: Value = serde_json::from_str(stdout(&result).trim()).unwrap();
        let facts = [&done["type"], &done["outcome"], &done["error"]];
        assert_eq!(facts, [&json!("done"), &Value::Null, &json!("InvalidYaml")]);
        // The facts that locate it: the parser's reason, the file, the line.
        let detail = done["detail"].as_str().unwrap();
        assert!(
            detail.starts_with(expected.strip_prefix("lh: ").unwrap()),
            "{detail}"
        );
        assert!(
            detail.contains(" · path ~/config · line 1, column "),
            "{detail}"
        );
        let at = done["at"].as_str().unwrap();
        assert!(at.starts_with("crates/config/src/"), "{done}");
        assert!(
            stderr.contains("\"unknown\":true") && stderr.contains("^"),
            "{stderr}"
        );
        assert!(
            !stderr.contains("  at: "),
            "only LH_DEBUG shows where in lh: {stderr}"
        );
    }
    let help = |args: &[&str]| lh_testkit::output(lh(dir).args(args)).status.code();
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
    let replies = vec![response(&chat(Some(calls))), response(&chat(None))];
    // The program reads the call as JSON on stdin and answers by its exit.
    // It gets lh's environment whole.
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let setup = |url: &str| {
        let config = json!({"endpoint":url,"model":"fixture","allow_http":true,
            "api_key_command":"printf synthetic-held",
            "policy":{"shell":{"(?s).*":["./judge"]}}});
        configure(dir, config)
    };
    let peer = Peer::start(replies);
    setup(&peer.url);
    let judge = r#"#!/bin/sh
input=$(cat)
[ "$FIXTURE_API_KEY" = synthetic-named ] || exit 1
case $input in *'"profile":"fixture"'*) ;; *) exit 1;; esac
case $input in *'"text":"rm '*) echo '  no removing here  ' >&2; exit 2;; esac
case $input in *'"text":"touch '*) exit 1;; esac
exit 0
"#;
    script(&dir.join("judge"), judge);
    // `--json` last: text mode leaves it off.
    let turn = |session, json: bool| {
        let args = turn("config", session, "fixture");
        let mut command = lh(dir);
        command.env("FIXTURE_API_KEY", "synthetic-named");
        lh_testkit::output(command.args(&args[..args.len() - usize::from(!json)]))
    };
    lh_testkit::succeeded(&turn("./session", true));
    let requests = peer.finish();
    assert!(tool_result(&requests[1], "one").starts_with("exit 0\n"));
    let denied = tool_result(&requests[1], "two");
    let why = "not run: denied by policy: no removing here\n";
    assert!(denied.starts_with(why), "{denied}");
    let decided = decisions(dir, "session");
    assert_eq!(
        decided,
        [(json!("allow"), json!(1)), (json!("deny"), json!(1))]
    );
    // A program that answers ask stops a turn with no one to ask.
    let calls = json!([call(0, "three", "touch ran")]);
    let peer = Peer::start(vec![response(&chat(Some(calls)))]);
    setup(&peer.url);
    // Text mode, as a script runs it: what the caller must act on is stderr.
    let output = turn("./again", false);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    peer.finish();
    assert!(!dir.join("ran").exists());
    // stderr names the rule that asked, as `lh policy check` does.
    let stderr = stderr(&output);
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
    let last = decisions(dir, "again").pop();
    assert_eq!(last, Some((json!("ask"), json!(1))));
}
/// `--auto` allows what the configured policy denies, and its record names no
/// rule, so a log tells the bypass from a rule that decided.
#[test]
fn auto_allows_what_policy_denies_and_its_record_names_no_rule() {
    let calls = json!([call(0, "ran", "touch made")]);
    let replies = vec![response(&chat(Some(calls))), response(&chat(None))];
    let (tmp, peer) = fixture(replies, json!({"policy":{"shell":{"touch .*":"deny"}}}));
    lh_testkit::succeeded(&run_with(tmp.path(), "go", &["--auto"]));
    assert_eq!(tool_result(&peer.finish()[1], "ran"), "exit 0");
    assert!(tmp.path().join("made").exists());
    let last = log(tmp.path()).into_iter().rfind(|r| r["type"] == "policy");
    let last = last.unwrap();
    assert_eq!(last["decision"], json!("allow"), "{last}");
    assert!(last.get("rule").is_none(), "{last}");
}
/// A shell belongs to a profile: a file-level one is refused, naming the
/// field and the file, in `lh run` and in a command that only reads the file.
#[test]
fn a_file_level_shell_is_refused_by_every_load_path() {
    let tmp = lh_testkit::tempdir();
    // Written as text: the fixtures' helper would move it into the profile.
    let config = r#"{"default": "fixture", "allow_http": true, "shell": "printf sh",
            "policy": {"shell": "allow"},
            "profiles": {"fixture": {"endpoint": "http://127.0.0.1:1", "model": "fixture"}}}"#;
    fs::write(tmp.path().join("config"), config).unwrap();
    let run = turn("config", "./s", "one");
    for args in [
        &run[..7],
        &["policy", "check", "--config", "config", "shell", "pwd"],
    ] {
        let output = lh_testkit::output(lh(tmp.path()).args(args));
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let stderr = stderr(&output);
        assert!(stderr.starts_with("lh: InvalidConfig\n"), "{stderr}");
        let field = "\n  in: field `shell` of ~/config\n";
        assert!(stderr.contains(field), "{stderr}");
    }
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
    let check = |args: &[&str]| {
        let mut command = lh(tmp.path());
        command.args(["policy", "check", "--config", "config"]);
        let output = lh_testkit::output(command.args(args));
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
    let output = lh_testkit::output(lh(tmp.path()).args(args));
    assert_eq!(output.status.code(), Some(1));
    let stderr = stderr(&output);
    let names = stderr.contains("UnknownTool") && stderr.contains("shell, mcp, agent");
    assert!(names, "{stderr}");
}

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
        lh_testkit::output(command.args(args)).status.code(),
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
    lh_testkit::succeeded(&lh_testkit::output(lh(dir).args(args)));
    let log = log(dir);
    let program = log[0]["shell"][0].as_str().unwrap().to_owned();
    assert!(Path::new(&program).ends_with("bin/launcher"), "{program}");
    assert_eq!(
        fs::canonicalize(&program).unwrap(),
        fs::canonicalize(dir.join("bin/launcher")).unwrap()
    );
    shell[0] = json!(program);
    assert_eq!(log[0]["version"], lh_host::session::VERSION);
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
        lh_testkit::output(turned(dir, prompt).env("PATH", dir.join(bin)))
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
fn only_a_header_edit_replaces_a_saved_shell() {
    let original = probe("saved");
    let (tmp, peer) = launched(
        probes(&["first", "config", "profile", "after"]),
        original.clone(),
    );
    let dir = tmp.path();
    lh_testkit::succeeded(&run(dir, "first"));
    let path = log_path(dir);
    let before = fs::read(&path).unwrap();
    let header = log(dir)[0].clone();
    let mut config = config_of(dir);
    config["profiles"]["fixture"]["shell"] = lh_testkit::shell(&probe("changed-config"));
    write(&dir.join("config"), &config);
    lh_testkit::succeeded(&run(dir, "config changed"));
    config["default"] = json!("fixture");
    config["profiles"]["replacement"] = config["profiles"]["fixture"].clone();
    config["profiles"]["replacement"]["shell"] = lh_testkit::shell(&probe("changed-profile"));
    write(&dir.join("config"), config);
    let profile = ["--profile", "replacement"];
    lh_testkit::succeeded(&run_with(dir, "profile changed", &profile));
    assert!(fs::read(&path).unwrap().starts_with(&before));
    let log = log(dir);
    assert_eq!(log[0], header);
    assert_eq!(log[0]["shell"], original);
    assert_eq!(of_type(&log, "frame").len(), 1);
    let settings = of_type(&log, "settings").pop().unwrap();
    assert_eq!(settings["profile"], "replacement");
    let edited = edited_session_header(&fs::read(&path).unwrap(), |header| {
        header["shell"] = probe("owner-edited");
    });
    fs::write(&path, &edited).unwrap();
    lh_testkit::succeeded(&run(dir, "after the idle source edit"));
    assert!(fs::read(&path).unwrap().starts_with(&edited));
    let header = &records(&path)[0];
    assert_eq!(header["shell"], probe("owner-edited"));
    assert_eq!(header["created_ms"], log[0]["created_ms"]);
    let requests = peer.stop();
    assert_eq!(requests.len(), 8);
    for (index, id, name) in [
        (1, "first", "saved"),
        (3, "config", "saved"),
        (5, "profile", "saved"),
        (7, "after", "owner-edited"),
    ] {
        let expected = format!("exit 0\n\n{}", probed(name, "probe"));
        assert_eq!(tool_result(&requests[index], id), expected);
    }
    // The shell tool names the session's shell: the edit changes the prefix.
    assert_prefix_stable("chat_completions", &requests[..6]);
    assert_prefix_stable("chat_completions", &requests[6..]);
}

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
fn invalid_saved_shells_refuse_without_changing_session_bytes() {
    let (tmp, peer) = fixture(
        vec![response(&chat(None)); 2],
        json!({"api_key_command":"printf synthetic-key"}),
    );
    let dir = tmp.path();
    lh_testkit::succeeded(&run(dir, "create"));
    let path = log_path(dir);
    let original = fs::read(&path).unwrap();
    let current = format!("expected: {}", ::lh_host::session::VERSION);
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
        let copies = fs::read_dir(dir.join("session")).unwrap();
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
    assert_eq!(lh_testkit::output(&mut direct).status.code(), Some(0));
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
    assert_eq!(lh_testkit::output(&mut proxied).status.code(), Some(0));
    let head = &proxy.finish()[0].head;
    let line = format!("POST {endpoint} HTTP/1.1\r\n");
    assert!(head.starts_with(&line), "{head}");
    assert!(head.contains("host: origin.invalid:8080\r\n"), "{head}");
}

fn signal(child: &std::process::Child, signal: libc::c_int) {
    // SAFETY: the child is not reaped, so its PID is still this fixture's.
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, signal) }, 0);
}
#[test]
fn observed_cancellation_stops_batch_and_records_remaining_calls() {
    use std::{io::Read, process::Stdio, thread};
    let looping = "sh -c 'printf x >> counter; printf ready > ready; while :; do :; done'";
    let calls = json!([
        call(0, "one", looping),
        call(1, "two", "sh -c 'printf unsafe > marker'")
    ]);
    let (tmp, peer) = fixture(
        vec![response(&chat(Some(calls))), response(&chat(None))],
        json!({}),
    );
    let dir = tmp.path();
    let mut command = turned(dir, "fixture");
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let reader = thread::spawn(move || stdout.read_to_end(&mut Vec::new()).unwrap());
    let ready = lh_testkit::until(|| dir.join("ready").exists());
    let competing = run_in(dir);
    assert_eq!(competing.status.code(), Some(1));
    assert!(stderr(&competing).contains("SessionBusy"));
    signal(&child, libc::SIGTERM);
    // Startup and the competing-writer probe must not consume the cleanup budget.
    let code = exited(&mut child);
    lh_testkit::joined(reader);
    assert!(ready, "fixture command never started");
    assert_eq!(code, Some(130));
    assert!(!dir.join("marker").exists());
    let log = logged(dir);
    assert!(log.contains(r#""status":"cancelled""#));
    assert!(log.contains(r#""reason":"not_run""#));
    assert!(log.contains("Cancelled"));
    lh_testkit::succeeded(&run_in(dir));
    assert_eq!(read(dir, "counter"), b"x");
    assert!(!dir.join("marker").exists());
    peer.finish();
}

#[test]
fn broken_required_output_is_not_success() {
    use std::{os::unix::net::UnixStream, process::Stdio};
    let (reader, writer) = UnixStream::pair().unwrap();
    drop(reader);
    let tmp = lh_testkit::tempdir();
    let mut command = lh(tmp.path());
    let stdout = Stdio::from(std::os::fd::OwnedFd::from(writer));
    command.arg("--help").stdout(stdout).stderr(Stdio::null());
    assert!(!command.spawn().unwrap().wait().unwrap().success());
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
        io::{Error, ErrorKind, Read, Write},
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
        json!({"endpoint":peer.url,"model":"fixture","allow_http":true}),
    );
    let mut fds = [-1; 2];
    // SAFETY: pipe initializes two descriptor slots on success.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: successful pipe returned two new, separately owned descriptors.
    let (reader, writer) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [&reader, &writer] {
        // SAFETY: each descriptor is owned above. Only the child's explicitly
        // duplicated stdout may survive exec, not these fixture copies.
        let protected = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        assert_eq!(protected, 0);
    }
    let mut command = turned(tmp.path(), "fixture");
    let stdout = Stdio::from(writer.try_clone().unwrap());
    command.stdout(stdout).stderr(Stdio::null());
    let mut child = RunningScript {
        child: command.spawn().unwrap(),
        root: tmp.path().into(),
    };
    let mut socket = flooding.recv_timeout(lh_testkit::HANG).unwrap();
    socket.set_nonblocking(true).unwrap();
    // The provider observed the complete request and the flood. Never read
    // stdout: poll its spare writer until the pipe exerts backpressure, without
    // guessing its capacity or sleeping for readiness.
    let fd = writer.as_raw_fd();
    let mut writable = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    let full = lh_testkit::until(|| {
        let running = child.child.try_wait().unwrap().is_none();
        assert!(running, "script exited before cancellation");
        // SAFETY: one writable pollfd for the still-owned stdout pipe.
        let ready = unsafe { libc::poll(&mut writable, 1, 0) };
        if ready < 0 && Error::last_os_error().kind() == ErrorKind::Interrupted {
            return false;
        }
        assert!(ready >= 0, "stdout poll failed: {}", Error::last_os_error());
        let failed = libc::POLLERR | libc::POLLHUP | libc::POLLNVAL;
        assert_eq!(writable.revents & failed, 0);
        ready == 0
    });
    assert!(full, "stdout never reached backpressure");
    signal(&child.child, libc::SIGTERM);
    let code = exited(&mut child.child);
    let closed = lh_testkit::until(|| match socket.read(&mut [0; 1]) {
        Ok(read) => read == 0,
        Err(error) => match error.kind() {
            ErrorKind::WouldBlock | ErrorKind::Interrupted => false,
            ErrorKind::ConnectionReset => true,
            _ => panic!("provider closure: {error}"),
        },
    });
    assert!(
        closed,
        "cancellation did not close the incomplete provider stream"
    );
    drop((reader, writer));
    assert_eq!(code, Some(130));
    assert!(logged(tmp.path()).contains("Cancelled"));
    let log = log(tmp.path());
    assert_eq!(of_type(&log, "started").len(), 1);
    let done = of_type(&log, "done");
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["error"], "Cancelled");
    assert_eq!(peer.stop().len(), 1);
}

fn run_in(path: &Path) -> Output {
    run(path, "next message")
}
fn logged(path: &Path) -> String {
    fs::read_to_string(log_path(path)).unwrap()
}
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
    assert_eq!(lh_testkit::output(&mut first).status.code(), Some(4));
    let mut config = config_of(dir);
    config["profiles"]["fixture"]["api_key_command"] = "printenv SECOND_SYNTHETIC_KEY".into();
    let deny = json!({"shell": {"sh -c.*": "deny"}});
    for (policy, expected) in [(json!({}), 4), (deny, 0)] {
        config["policy"] = policy;
        write(&dir.join("config"), &config);
        let mut next = turned(dir, "new message");
        let result = lh_testkit::output(next.env("SECOND_SYNTHETIC_KEY", "synthetic-second"));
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
    assert_eq!(prompts(&dir.join("session")), 3);
    let log = logged(dir);
    assert!(!log.contains("synthetic-first") && !log.contains("synthetic-second"));
}

#[test]
fn a_session_keeps_its_frame_until_the_config_is_applied() {
    let replies = [chat(None), chat(None), stream("openai_responses", None)];
    let (tmp, peer) = fixture(
        replies.iter().map(|reply| response(reply)).collect(),
        json!({"rules":["rules.md"],"policy":null,"shell":null}),
    );
    let dir = tmp.path();
    fs::write(dir.join("rules.md"), "original instructions\n").unwrap();
    let config = config_of(dir);
    lh_testkit::succeeded(&run_in(dir));
    let original = read(dir, "session/conversation.jsonl");
    // The profile's key belongs to its endpoint, and requests go to the
    // frame's: a changed endpoint sends nothing until applied.
    let different = format!("{}/different", peer.url);
    let mut moved = config.clone();
    moved["profiles"]["fixture"]["endpoint"] = json!(different);
    write(&dir.join("config"), moved);
    let result = run_in(dir);
    assert_eq!(result.status.code(), Some(1));
    assert!(
        stderr(&result).contains("EndpointChanged"),
        "{}",
        stderr(&result)
    );
    let after = read(dir, "session/conversation.jsonl");
    assert!(after.starts_with(&original));
    let added: Value = serde_json::from_slice(&after[original.len()..]).unwrap();
    assert_eq!(added["type"], "diagnostic");
    assert_eq!(added["error"], "EndpointChanged");
    // A changed wire, model or instructions reach the session only when
    // applied; until then each turn says what applying would cost.
    let mut changed = config.clone();
    changed["profiles"]["fixture"]["model"] = json!("different-model");
    changed["profiles"]["fixture"]["wire"] = json!("openai_responses");
    write(&dir.join("config"), &changed);
    fs::write(dir.join("rules.md"), "changed instructions\n").unwrap();
    let unapplied = run_in(dir);
    lh_testkit::succeeded(&unapplied);
    let warning = "config changed: `--profile fixture` applies it \
                   (changes wire, model, instructions; re-reads the conversation";
    assert!(
        stdout(&unapplied).contains(warning),
        "{}",
        stdout(&unapplied)
    );
    changed["profiles"]["fixture"]["endpoint"] = json!(different);
    write(&dir.join("config"), &changed);
    let applied = run_with(dir, "applied", &["--profile", "fixture"]);
    lh_testkit::succeeded(&applied);
    let note = "lh: profile fixture: changes endpoint, wire, model, instructions; \
                re-reads the conversation";
    assert!(stderr(&applied).contains(note), "{}", stderr(&applied));
    let frames: Vec<_> = (of_type(&log(dir), "frame").into_iter())
        .map(|r| [r["endpoint"].clone(), r["wire"].clone(), r["model"].clone()])
        .collect();
    let first = [json!(peer.url), json!("chat_completions"), json!("fixture")];
    let later = [
        json!(different),
        json!("openai_responses"),
        json!("different-model"),
    ];
    assert_eq!(frames, [first, later]);
    let requests = peer.finish();
    let bodies: Vec<Value> = requests.iter().map(body).collect();
    assert_eq!(bodies.len(), 3);
    // Until applied, all but the new messages is the same, byte for byte.
    let (mut before, mut after) = (bodies[0].clone(), bodies[1].clone());
    let (old, new) = (before["messages"].take(), after["messages"].take());
    assert_eq!(before.to_string(), after.to_string());
    assert_eq!(old.as_array().unwrap()[..], new.as_array().unwrap()[..2]);
    assert!(old.to_string().contains("original instructions"));
    let head = &requests[2].head;
    assert!(head.starts_with("POST /different "), "{head}");
    assert_eq!(bodies[2]["model"], "different-model");
    assert!(bodies[2].get("messages").is_none() && bodies[2]["input"].is_array());
    let input = bodies[2]["input"].to_string();
    assert!(
        input.contains("next message") && input.contains("applied"),
        "{input}"
    );
    assert!(bodies[2].to_string().contains("changed instructions"));
}

/// Responses' reasoning goes back only to the model that wrote it; Claude's
/// API keeps what another model can read, but thinking goes back only while
/// the prefix before it, system message included, is unchanged.
#[test]
fn another_model_drops_reasoning_only_where_the_wire_checks_the_model() {
    for wire in WIRES {
        let claude = wire == "anthropic_messages";
        let count = if claude { 3 } else { 2 };
        let replies = (0..count).map(|_| response(&stream(wire, None))).collect();
        let (tmp, peer) = fixture(
            replies,
            json!({"wire":wire,"max_tokens":64,"policy":null,"shell":null}),
        );
        let dir = tmp.path();
        lh_testkit::succeeded(&run_in(dir));
        let mut config = config_of(dir);
        let apply = |config: &Value| {
            write(&dir.join("config"), config);
            let applied = run_with(dir, "applied", &["--profile", "fixture"]);
            lh_testkit::succeeded(&applied);
            stderr(&applied).contains("; leaves out reasoning")
        };
        config["profiles"]["fixture"]["model"] = json!("different-model");
        let drops = wire == "openai_responses";
        assert_eq!(apply(&config), drops, "{wire}");
        let mut expected = vec![0, drops as u64];
        if claude {
            // The note says so before new instructions apply.
            fs::write(dir.join("rules.md"), "new rules").unwrap();
            config["profiles"]["fixture"]["rules"] = json!(["rules.md"]);
            assert!(apply(&config), "{wire}");
            // Both earlier replies go without their thinking.
            expected.push(2);
        }
        let requests = peer.finish();
        let sent = body(&requests[1]).to_string();
        let sealed =
            sent.contains("opaque-synthetic-reasoning") || sent.contains("synthetic-signature");
        assert_eq!(sealed, wire != "chat_completions" && !drops, "{wire}");
        assert_eq!(unsent(dir), expected, "{wire}");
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
    let dir = tmp.path();
    lh_testkit::succeeded(&run(dir, "first"));
    for (model, prompt) in [
        ("model-b", "second"),
        ("model-a", "return"),
        ("model-a", "later"),
    ] {
        let before = read(dir, "session/conversation.jsonl");
        let output = run_with(dir, prompt, &["--model", model]);
        lh_testkit::succeeded(&output);
        assert!(read(dir, "session/conversation.jsonl").starts_with(&before));
        if prompt == "later" {
            continue;
        }
        let stderr = stderr(&output);
        // B omits A's seal; returning A restores it but omits B's. The
        // unchanged omitted-reply count must not suppress the second warning.
        let note = if model == "model-b" {
            "reasoning"
        } else {
            "; leaves out reasoning from 1 reply"
        };
        assert!(stderr.contains(note), "{model}: {stderr}");
        assert!(stderr.contains("re-reads ~100 tokens"), "{stderr}");
        assert!(!stderr.contains('$'), "no price is known: {stderr}");
    }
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
    let text = a.to_string();
    assert!(text.contains("answer-b") && text.contains("sealed-a") && !text.contains("sealed-b"));
    let log = log(dir);
    let states: Vec<_> = (log.iter())
        .filter_map(|r| r["message"]["provider_state"].as_object())
        .collect();
    assert_eq!(states.len(), 4);
    assert_eq!(
        [&states[0]["model"], &states[1]["model"]],
        ["model-a", "model-b"]
    );
    assert_eq!(states[0]["output"][0]["encrypted_content"], "sealed-a");
    assert_eq!(states[1]["output"][0]["encrypted_content"], "sealed-b");
    for item in states[0]["output"].as_array().unwrap() {
        assert!(a.as_array().unwrap().contains(item), "{a}");
    }
    assert_eq!(unsent(dir), [0, 1, 1, 1]);
    for attempt in of_type(&log, "attempt") {
        assert_eq!(attempt["usage"]["prompt_tokens"], 100);
        assert!(attempt["usage"]["cost"].is_null());
        assert!(attempt["cost_usd_estimate"].is_null(), "{attempt}");
    }
    assert_prefix_stable(wire, &requests[2..]);
}

#[test]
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
    lh_testkit::succeeded(&lh_testkit::output(lh(dir).args(args).arg("task.md")));
    let mut stdin = lh(dir);
    stdin.args(args).arg("-").stdin(piped);
    lh_testkit::succeeded(&lh_testkit::output(&mut stdin));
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
    assert_eq!(prompts(&dir.join("session")), 2);
    let requests = peer.finish();
    assert_eq!(requests.len(), 3);
    // A call still runs where lh runs, which is where the test started it.
    let root = dir.canonicalize().unwrap();
    let at = format!("exit 0\n\n{}\n", root.display());
    assert_eq!(tool_result(&requests[2], "where"), at);
}

#[test]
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
        let next = dir.join("session/tool-1.bin");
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
    let kind = |line: &&str| serde_json::from_str::<Value>(line).unwrap()["type"] == kind;
    stdout(output).lines().filter(kind).count()
}
fn answers(log: &[Value]) -> Vec<&Value> {
    log.iter()
        .filter(|r| r["message"]["role"] == "assistant")
        .collect()
}
fn cut(delta: Value) -> String {
    events(&[json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]})])
}

/// Chat and Responses continue a broken stream from the text it showed;
/// Claude has no reply to continue from, so a broken stream drops what it
/// showed and the retry sends the same request.
#[test]
fn broken_stream_continues_from_the_text_already_shown() {
    for wire in WIRES {
        let truncated = match wire {
            "chat_completions" => cut(json!({"content":"shown-text"})),
            "openai_responses" => events(&[
                json!({"type":"response.created","response":{"id":"response-fixture"}}),
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"m","role":"assistant","status":"in_progress","content":[]}}),
                json!({"type":"response.output_text.delta","item_id":"m","output_index":0,"content_index":0,"delta":"shown-text"}),
            ]),
            _ => claude_cut(),
        };
        let replies = vec![response(&truncated), response(&stream(wire, None))];
        let (tmp, peer) = fixture(replies, json!({"wire":wire}));
        let output = run_in(tmp.path());
        assert!(output.status.success(), "{wire}: {}", stderr(&output));
        assert_eq!(kinds(&output, "attempt"), 2, "{wire}");
        let requests = peer.finish();
        assert_eq!(requests.len(), 2, "{wire}");
        if wire == "anthropic_messages" {
            assert_eq!(kinds(&output, "dropped"), 1);
            assert_eq!(requests[0].body, requests[1].body);
            assert!(!logged(tmp.path()).contains("shown-text"));
            continue;
        }
        // The second attempt sends the shown text back as an assistant message.
        let body = body(&requests[1]);
        let input = body.get("messages").or(body.get("input")).unwrap();
        let last = input.as_array().unwrap().last().unwrap();
        assert_eq!(last["role"], "assistant", "{wire}");
        assert!(last.to_string().contains("shown-text"), "{wire}");
        let log = log(tmp.path());
        let assistant = answers(&log);
        assert_eq!(assistant.len(), 2, "{wire}");
        assert_eq!(assistant[0]["message"]["content"], "shown-text", "{wire}");
        assert!(assistant[0]["usage"].is_null());
    }
}
fn claude_cut() -> String {
    lh_testkit::named(&[
        json!({"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"usage":{"input_tokens":3,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"shown-text"}}),
    ])
}

/// Each retry drops what a broken Claude stream showed; with no retry left,
/// it fails, and nothing more is dropped.
#[test]
fn a_broken_claude_stream_out_of_retries_drops_nothing_more() {
    let replies = vec![response(&claude_cut()); 1 + RETRIES];
    let (tmp, peer) = fixture(replies, json!({"wire":"anthropic_messages"}));
    let output = run_in(tmp.path());
    assert_eq!(output.status.code(), Some(1));
    // Each retry follows a drop, the last attempt none: a drop comes after the
    // attempt it undoes, before the next request. The live follower may replay
    // earlier attempts' lines after the last one (ledger RT07, M16), each from
    // its `requested`, so only what precedes such a replay belongs to the last
    // attempt; the log's attempts count the retries.
    let stdout = stdout(&output);
    let types: Vec<String> = (stdout.lines())
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["type"].to_string())
        .collect();
    let last = types.iter().rposition(|t| t == "\"attempt\"").unwrap();
    assert!(types[..last].contains(&"\"dropped\"".into()), "{stdout}");
    let mut own = (types[last + 1..].iter()).take_while(|t| *t != "\"requested\"");
    assert!(!own.any(|t| t == "\"dropped\""), "{stdout}");
    let log = log(tmp.path());
    let retried: Vec<_> = (of_type(&log, "attempt").iter())
        .map(|r| !r["retry_ms"].is_null())
        .collect();
    assert_eq!(retried, [vec![true; RETRIES], vec![false]].concat());
    peer.finish();
}

#[test]
fn reasoning_only_truncation_continues() {
    let truncated = cut(json!({"reasoning":"half a thought"}));
    let (tmp, peer) = fixture(vec![response(&truncated), response(&chat(None))], json!({}));
    assert!(run_in(tmp.path()).status.success());
    let body = body(&peer.finish()[1]);
    let last = body["messages"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["role"], "assistant");
    assert_eq!(last["reasoning"], "half a thought");
}

#[test]
fn persisted_thought_only_chat_work_continues_with_a_native_tool_loop() {
    let work = "sh -c 'printf prior-work; printf x >> counter'";
    let truncated = cut(json!({"reasoning":"half a thought"}));
    let (tmp, source) = fixture(
        vec![
            response(&chat(Some(json!([call(0, "old-work", work)])))),
            response(&truncated),
        ],
        json!({}),
    );
    let dir = tmp.path();
    let work = "sh -c 'printf destination-work; printf y >> counter'";
    let native = Peer::start(vec![
        response(&stream(
            "anthropic_messages",
            Some(json!([call(0, "new-work", work)])),
        )),
        answer("anthropic_messages", "continued"),
    ]);
    with_native(dir, &native.url, json!({}));
    let first = run(dir, "original task");
    assert_eq!(first.status.code(), Some(1));
    // The thought-only reply broke; its continuations found no provider.
    let attempts = of_type(&log(dir), "attempt")
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    let broke = attempts.iter().any(|r| r["error"] == "IncompleteStream");
    assert!(broke, "{}", stderr(&first));
    assert_eq!(source.stop().len(), 2);
    let before = read(dir, "session/conversation.jsonl");
    let old = log(dir);
    let thought = old
        .iter()
        .find(|r| r["message"]["reasoning"] == "half a thought");
    let thought = thought.unwrap();
    assert_eq!(thought["message"]["content"], "");
    let resumed = run_with(dir, "continue natively", &["--profile", "native"]);
    lh_testkit::succeeded(&resumed);
    let stderr = stderr(&resumed);
    assert!(
        stderr.contains("; leaves out reasoning from 1 reply"),
        "{stderr}"
    );
    assert_eq!(read(dir, "counter"), b"xy");
    assert!(read(dir, "session/conversation.jsonl").starts_with(&before));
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
        let messages = sent["messages"].as_array().unwrap().iter();
        for message in messages.filter(|m| m["role"] == "assistant") {
            let blocks = message["content"].as_array().unwrap();
            assert!(!blocks.is_empty(), "{sent}");
            let blank =
                |b: &Value| b["type"] == "text" && b["text"].as_str().unwrap().trim().is_empty();
            assert!(!blocks.iter().any(blank), "{sent}");
        }
    }
    assert!(tool_result(&requests[1], "new-work").contains("destination-work"));
    assert_prefix_stable("anthropic_messages", &requests);
    let after = log(dir);
    assert!(
        after.contains(thought),
        "stored thinking is never projected away"
    );
    let attempts = of_type(&after, "attempt");
    assert_eq!(attempts.len(), 2 + RETRIES + 2);
    for attempt in &attempts[2 + RETRIES..] {
        assert_eq!(attempt["unsent_thinking"], 1, "{attempt}");
    }
}

/// Blank final replies, and on Chat a completed reply of only a thought, are
/// retried with the same request, and neither the blank nor the thought kept.
#[test]
fn blank_final_replies_retry_without_changing_history_on_each_wire() {
    let thought = events(&[
        json!({"choices":[{"index":0,"delta":{"reasoning":"not a final answer","content":" \t"},"finish_reason":"stop"}]}),
    ]) + "data: [DONE]\n\n";
    for wire in WIRES {
        let blank = match wire {
            "chat_completions" => response(&thought),
            _ => answer(wire, " \t\n "),
        };
        let replies = vec![answer(wire, ""), blank, answer(wire, "usable answer")];
        let (tmp, peer) = fixture(replies, json!({"wire":wire,"retry_budget_s":5}));
        lh_testkit::succeeded(&run(tmp.path(), "answer"));
        let requests = peer.stop();
        assert_eq!(requests.len(), 3, "{wire}");
        assert_eq!(requests[0].body, requests[1].body, "{wire}");
        assert_eq!(requests[1].body, requests[2].body, "{wire}");
        let log = log(tmp.path());
        let attempts = of_type(&log, "attempt");
        assert_eq!(attempts.len(), 3);
        for (attempt, floor) in attempts[..2].iter().zip([500, 1000]) {
            assert_eq!(attempt["error"], "EmptyResponse", "{wire}: {attempt}");
            assert!((floor..floor * 2).contains(&attempt["retry_ms"].as_u64().unwrap()));
        }
        assert!(attempts[2]["error"].is_null());
        let replies = answers(&log);
        assert_eq!(replies.len(), 1, "{wire}");
        assert_eq!(replies[0]["message"]["content"], "usable answer");
        assert!(replies[0]["message"]["reasoning"].is_null());
        assert!(!logged(tmp.path()).contains("not a final answer"));
    }
}

/// The log alone answers an analysis of a past session: what answered, which
/// turn each record belongs to, which request each reply came from, what each
/// command did, and how the turn ended.
#[test]
fn the_log_numbers_turns_and_carries_the_facts() {
    let calls = json!([
        call(0, "call-2", "printf two"),
        call(1, "call-3", "printf three")
    ]);
    let replies = vec![
        response(&chat(Some(json!([call(0, "call-1", "printf one")])))),
        response(&chat(Some(calls))),
        response(&chat(None)),
    ];
    let (tmp, peer) = fixture(replies, json!({"reasoning_effort":"high"}));
    let output = run_with(tmp.path(), "fixture", &["--effort", "low"]);
    lh_testkit::succeeded(&output);
    let url = peer.url.clone();
    peer.finish();
    let log = log(tmp.path());
    // What answered: the header, what requests carry, then the settings.
    let header = (log[0]["type"].as_str(), log[0]["version"].as_u64());
    assert_eq!(header, (Some("session"), Some(lh_host::session::VERSION)));
    let frame = [
        &log[1]["type"],
        &log[1]["model"],
        &log[1]["endpoint"],
        &log[1]["wire"],
    ];
    assert_eq!(
        frame,
        [
            &json!("frame"),
            &json!("fixture"),
            &json!(url),
            &json!("chat_completions")
        ]
    );
    assert_eq!(log[1]["effort"], "low", "the explicit effort");
    let settings = [&log[2]["type"], &log[2]["profile"], &log[2]["effort"]];
    assert_eq!(settings, ["settings", "fixture", "low"]);
    // Idle admission records the prompt's receipt and its run together.
    let (accepted, started) = (&log[3], &log[4]);
    assert_eq!(
        [&accepted["type"], &started["type"]],
        ["accepted", "started"]
    );
    assert!(started["at_ms"].is_u64());
    assert_eq!(started["inputs"], json!([accepted["input"]]));
    // Every reply follows the attempt that brought it.
    let kind = |r: &Value| match (r["type"].as_str().unwrap(), &r["message"]["role"]) {
        ("message", role) => role.as_str().unwrap().to_owned(),
        (kind, _) => kind.to_owned(),
    };
    let kinds: Vec<_> = log[5..].iter().map(kind).collect();
    let expected = "user attempt assistant policy tool attempt assistant policy policy tool \
                    tool attempt assistant done";
    assert_eq!(kinds, expected.split_whitespace().collect::<Vec<_>>());
    for attempt in of_type(&log, "attempt") {
        let facts = (attempt["attempt"].as_u64(), attempt["http_status"].as_u64());
        assert_eq!(facts, (Some(1), Some(200)));
        assert!(
            attempt["error"].is_null() && attempt["ms"].is_u64(),
            "{attempt}"
        );
        assert_eq!(attempt["body_sha256"].as_str().unwrap().len(), 16);
    }
    let tools = log.iter().filter(|r| r["message"]["role"] == "tool");
    for (index, tool) in tools.enumerate() {
        let result = &tool["message"]["result"];
        let ended = (result["status"].as_str(), result["exit_code"].as_u64());
        assert_eq!(ended, (Some("exited"), Some(0)));
        assert_eq!(result["artifact"], format!("tool-{index}.bin"));
        let timed = result["elapsed_ms"].is_u64() && result["error"].is_null();
        assert!(timed, "{result}");
    }
    let done = log.last().unwrap();
    assert_eq!(done["outcome"], "completed");
    assert!(
        done["error"].is_null() && done["total_ms"].is_u64(),
        "{done}"
    );
    // `--json` printed the same records, in the same order.
    let live = [
        "requested",
        "generating",
        "text",
        "reasoning",
        "warning",
        "status",
    ];
    let printed: Vec<Value> = (stdout(&output).lines())
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|event: &Value| !live.contains(&event["type"].as_str().unwrap()))
        .collect();
    assert_eq!(printed, log[2..]);
}

fn streaming(length: impl std::fmt::Display) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
    )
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
        let (tmp, _) = fixture(Vec::new(), json!({"endpoint":endpoint}));
        let mut command = turned(tmp.path(), "next message");
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut socket = lh_testkit::accept(&listener);
        lh_testkit::read_request(&mut socket);
        let piece = cut(json!({"content":"."}));
        let pieces = 8;
        let body = piece.repeat(pieces) + &chat(None);
        socket.write_all(streaming(body.len()).as_bytes()).unwrap();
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
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        process::Stdio,
        sync::mpsc,
        thread,
    };
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (sender, next) = mpsc::channel();
    let serving = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        lh_testkit::read_request(&mut socket);
        let piece = cut(json!({"content":"kept-text"}));
        let head =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 100000\r\n\r\n";
        let _ = socket.write_all(format!("{head}{piece}").as_bytes());
        // Stall until the client gives up.
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let _ = socket.read(&mut [0; 1]);
        let (mut socket, _) = listener.accept().unwrap();
        sender.send(lh_testkit::read_request(&mut socket)).unwrap();
        let _ = socket.write_all(&response(&chat(None)));
    });
    let (tmp, _) = fixture(Vec::new(), json!({"endpoint":endpoint}));
    let mut command = turned(tmp.path(), "first");
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    // Cancel only after the text has reached the reader.
    let text = |line: &str| line.contains("\"type\":\"text\"");
    assert!(lines.by_ref().any(|line| text(&line.unwrap())));
    signal(&child, libc::SIGTERM);
    let rest = thread::spawn(move || lines.for_each(drop));
    assert_eq!(exited(&mut child), Some(130));
    lh_testkit::joined(rest);
    lh_testkit::succeeded(&run_in(tmp.path()));
    let request = next.recv_timeout(lh_testkit::HANG).unwrap();
    lh_testkit::joined(serving);
    let body = body(&request);
    let messages = body["messages"].as_array().unwrap();
    let roles: Vec<_> = messages
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["system", "user", "assistant", "user"]);
    assert_eq!(body["messages"][2]["content"], "kept-text");
}

#[test]
fn interrupted_calls_are_closed_and_the_session_continues() {
    let counter = |c: char| format!("sh -c 'printf {c} >> counter'");
    let batch = json!([call(0, "one", &counter('x')), call(1, "two", &counter('y'))]);
    let third = json!([call(0, "third", &counter('z'))]);
    let replies = [Some(batch), None, Some(third), None].map(|calls| response(&chat(calls)));
    let (tmp, peer) = fixture(replies.into(), json!({}));
    let dir = tmp.path();
    assert!(run_in(dir).status.success());
    // Keep only the batch policy fence: both calls ran but all results were lost.
    let path = log_path(dir);
    let mut values = log(dir);
    let first = values.iter().position(|r| r["message"]["role"] == "tool");
    values.truncate(first.unwrap());
    write_records(&path, &values);
    // And as if it died while writing the next record.
    let mut damaged = fs::read(&path).unwrap();
    damaged.extend(b"{\"type\":\"pol");
    fs::write(&path, &damaged).unwrap();
    // The next run drops the cut line, keeping the log as it was.
    let output = run_in(dir);
    lh_testkit::succeeded(&output);
    let shown = stdout(&output);
    assert!(
        shown.contains("the log ended in a line cut short"),
        "{shown}"
    );
    assert_eq!(read(dir, "session/damaged-1.jsonl"), damaged);
    let kept = fs::read(&path).unwrap();
    assert!(kept.starts_with(&damaged[..damaged.len() - 11]));
    assert!(!String::from_utf8_lossy(&kept).contains("{\"type\":\"pol\n"));
    let body = body(&peer.finish()[2]);
    let messages = body["messages"].as_array().unwrap();
    let interrupted =
        "interrupted: the harness stopped while this call was pending; it may have run";
    for (n, message) in messages[3..5].iter().enumerate() {
        let expected = format!("{interrupted}\nload \"{n}\" for the output so far");
        assert_eq!(message["content"], expected);
    }
    assert!(messages[3].get("result").is_none());
    assert_eq!(read(dir, "counter"), b"xyz");
    let artifacts: Vec<_> = (log(dir).iter())
        .filter_map(|r| r["message"].get("result"))
        .map(|r| r["artifact"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(artifacts, ["tool-0.bin", "tool-1.bin", "tool-2.bin"]);
    assert!(dir.join("session/tool-0.bin").exists());
    assert!(dir.join("session/tool-1.bin").exists());
}

#[test]
fn json_streams_reasoning_records_it_and_replays_it_from_the_session() {
    let stream = events(&[
        json!({"choices":[{"index":0,"delta":{"reasoning":"weighing options"},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{"content":"finished"},"finish_reason":"stop"}]}),
    ]) + "data: [DONE]\n\n";
    let (tmp, peer) = fixture(vec![response(&stream), response(&chat(None))], json!({}));
    let output = run_in(tmp.path());
    lh_testkit::succeeded(&output);
    let events: Vec<Value> = (stdout(&output).lines())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let thought = |e: &Value| e["type"] == "reasoning" && e["content"] == "weighing options";
    assert!(events.iter().any(thought));
    // `--json` prints the record as the log keeps it.
    let assistant = (events.iter()).find(|e| e["message"]["role"] == "assistant");
    let assistant = assistant.unwrap();
    assert_eq!(assistant["message"]["content"], "finished");
    assert_eq!(assistant["message"]["reasoning"], "weighing options");
    assert!(log(tmp.path()).contains(assistant));
    // The next request replays the recorded trace verbatim.
    assert!(run_in(tmp.path()).status.success());
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    let body = body(&requests[1]);
    let messages = body["messages"].as_array().unwrap();
    let assistant = messages.iter().find(|m| m["role"] == "assistant").unwrap();
    assert_eq!(assistant["reasoning"], "weighing options");
}

#[test]
fn headless_effort_flag_overrides_the_profile_default() {
    let replies = vec![response(&chat(None)); 2];
    let (tmp, peer) = fixture(replies, json!({"reasoning_effort":"medium"}));
    let run = |session: &str, effort: &[&str]| {
        let args = turn("config", session, "next message");
        let mut command = lh(tmp.path());
        lh_testkit::output(command.args(&args[..7]).args(effort))
    };
    assert!(run("./session", &[]).status.success());
    assert!(run("./flagged", &["--effort", "default"]).status.success());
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
    let signature = json!({"type":"reasoning.text","signature":"c3luLXNpZw==","format":"anthropic-claude-v1","index":0});
    let first = events(&[
        thinking(text("Let me ")),
        thinking(text("look.")),
        thinking(signature),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[call(0, "call-1", "true")]},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":20,
            "prompt_tokens_details":{"cached_tokens":800,"cache_write_tokens":150}}}),
    ]) + "data: [DONE]\n\n";
    let cache = json!({"cache_control":{"type":"ephemeral","ttl":"1h"}});
    let replies = vec![response(&first), response(&chat(None))];
    let (tmp, peer) = fixture(replies, json!({"extra_body":cache}));
    lh_testkit::succeeded(&run_in(tmp.path()));
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(body(request)["cache_control"], cache["cache_control"]);
    }
    assert_prefix_stable("chat_completions", &requests);
    let log = log(tmp.path());
    let usage = &of_type(&log, "attempt")[0]["usage"];
    assert_eq!(
        [&usage["cached_tokens"], &usage["cache_write_tokens"]],
        [800, 150]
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
        let dir = tmp.path();
        lh_testkit::succeeded(&run_in(dir));
        let mut profile: &[&str] = &[];
        match change {
            // A limit the shell tool's schema names, applied below.
            "tools" => {
                let mut config = config_of(dir);
                config["command_timeout_s"] = json!(61);
                write(&dir.join("config"), config);
                profile = &["--profile", "fixture"];
            }
            // As the edit view writes it: the first prompt changed, the rest
            // kept.
            "edit" => {
                let history = lh_host::session::history(
                    &dir.join("session"),
                    &lh_host::cancel::Flag::new(false),
                )
                .unwrap();
                let sources = &history.sources;
                let edit = json!({"type":"edit", "kind":"manual", "messages":[
                    sources[0], {"role":"user","content":"edited"},
                    sources[2], sources[3], sources[4]
                ]});
                let mut file = fs::OpenOptions::new()
                    .append(true)
                    .open(log_path(dir))
                    .unwrap();
                std::io::Write::write_all(&mut file, format!("{edit}\n").as_bytes()).unwrap();
            }
            _ => {}
        }
        lh_testkit::succeeded(&run_with(dir, "next message", profile));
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
        reported("chat_completions", &thought("one", text("first")), 10000),
        response(&thought("sum", text("the summary"))),
        response(&thought("three", text("second"))),
        response(&chat(None)),
    ];
    let (tmp, peer) = fixture(replies, json!({"compact_threshold":10000}));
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
    assert_eq!(signed(&requests[2]), [false, false]);
    assert_eq!(signed(&requests[3]), [false, false, true]);
}

/// A provider's wait after 429 or 5xx: a retry waits at least that long; a wait
/// longer than the configured retry budget fails at once naming it, as does a
/// wait too long for a u64, naming the longest wait.
#[test]
fn a_provider_wait_is_kept_or_ends_the_call() {
    let busy = |status: &str, wait: &str| {
        format!(
            "HTTP/1.1 {status}\r\nRetry-After: {wait}\r\nRequest-Id: req-{wait}\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    };
    let huge = "99999999999999999999";
    let replies = vec![
        busy("429 Too Many Requests", "3"),
        response(&chat(None)),
        busy("503 Unavailable", "9"),
        busy("429 Too Many Requests", huge),
    ];
    let (tmp, peer) = fixture(replies, json!({"retry_budget_s":5}));
    let dir = tmp.path();
    lh_testkit::succeeded(&run_in(dir));
    let attempt = of_type(&log(dir), "attempt")[0].clone();
    assert_eq!(attempt["retry_ms"], 3000);
    let detail = "HttpStatus · status 429 · retry after 3s · provider 429: request req-3";
    assert_eq!(attempt["detail"], detail);
    let output = run_in(dir);
    assert_eq!(output.status.code(), Some(1));
    let stderr = stderr(&output);
    assert!(
        stderr.contains("retry after: 9s") && stderr.contains("req-9"),
        "{stderr}"
    );
    assert_eq!(run_in(dir).status.code(), Some(1));
    assert_eq!(peer.finish().len(), 4);
    let attempt = of_type(&log(dir), "attempt").pop().unwrap().clone();
    assert!(attempt["retry_ms"].is_null(), "{attempt}");
    let detail = format!(
        "HttpStatus · status 429 · retry after 18446744073709551615s · provider 429: request req-{huge}"
    );
    assert_eq!(attempt["detail"], detail);
}

fn error_reply(status: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

#[test]
fn model_requests_are_not_capped_by_a_step_budget() {
    // The turn keeps going until the model stops calling tools.
    let call = |i| json!([call(0, &format!("call-{i}"), "sh -c 'printf x >> counter'")]);
    let mut replies: Vec<_> = (0..20).map(|i| response(&chat(Some(call(i))))).collect();
    replies.push(response(&chat(None)));
    let (tmp, peer) = fixture(replies, json!({}));
    lh_testkit::succeeded(&run(tmp.path(), "fixture"));
    assert_eq!(read(tmp.path(), "counter").len(), 20);
    assert_eq!(peer.finish().len(), 21);
}

fn answer(wire: &str, text: &str) -> Vec<u8> {
    let stream = stream(wire, None).replace("\"finished\"", &json!(text).to_string());
    reported(wire, &stream, 1)
}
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
/// A reply that calls `true` as call `id`, reporting 100 prompt tokens: past
/// a threshold of 100, the turn compacts after it.
fn work(wire: &str, id: &str) -> Vec<u8> {
    reported(
        wire,
        &stream(wire, Some(json!([call(0, id, "true")]))),
        10000,
    )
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
    let text = |content: &Value| match content.as_array() {
        Some(parts) => parts
            .iter()
            .map(|p| p["text"].as_str().unwrap_or(""))
            .collect(),
        None => content.as_str().unwrap_or("").to_owned(),
    };
    let items = body[key].as_array().unwrap().iter();
    sent.extend((items.filter(|item| item["role"].is_string())).map(|item| {
        (
            item["role"].as_str().unwrap().to_owned(),
            text(&item["content"]),
        )
    }));
    sent
}
fn last_sent(wire: &str, captured: &lh_testkit::Captured) -> String {
    sent(wire, captured).pop().unwrap().1
}
fn said(role: &str, text: &str) -> (String, String) {
    (role.into(), text.into())
}
fn failed_compaction(error: &str) -> String {
    format!(r#""type":"compacted","error":"{error}""#)
}

#[test]
fn a_threshold_compaction_extends_the_cached_request_and_keeps_only_the_summary() {
    for wire in WIRES {
        let calls = json!([call(0, "call-1", "echo tool-output")]);
        let replies = vec![
            reported(wire, &stream(wire, Some(calls)), 10000),
            answer(wire, "the summary"),
            answer(wire, "after the compaction"),
            answer(wire, "second answer"),
        ];
        // The config's own prompts replace the built-in ones.
        let extra = json!({"wire":wire,"compact":["snips/compact"],"compact_threshold":10000});
        let (tmp, peer) = fixture(replies, extra);
        let dir = tmp.path();
        fs::create_dir(dir.join("snips")).unwrap();
        fs::write(dir.join("snips/compact"), "Summarize.").unwrap();
        // Text mode: the summary is not the answer.
        let output = lh_testkit::output(lh(dir).args(&turn("config", "./session", "first")[..7]));
        lh_testkit::succeeded(&output);
        assert_eq!(stdout(&output), "after the compaction\n", "{wire}");
        lh_testkit::succeeded(&run(dir, "second"));
        let requests = peer.finish();
        assert_eq!(requests.len(), 4, "{wire}");
        // Each request repeats the one before it, until the edit deletes.
        assert_prefix_stable(wire, &requests[..2]);
        assert_prefix_stable(wire, &requests[2..]);
        // The compaction request is the one before, its results, and the prompt.
        assert_eq!(last_sent(wire, &requests[1]), "Summarize.", "{wire}");
        let last = sent(wire, &requests[1]).pop().unwrap();
        assert_eq!(last.0, "user", "{wire}");
        // The turn goes on after the resume prompt, and the second turn
        // carries none of what the edit deleted.
        let mut expected = sent(wire, &requests[0])[..1].to_vec();
        expected.push(checkpoint("the summary"));
        let prior = sent(wire, &requests[1]);
        expected.extend_from_slice(&prior[1..prior.len() - 1]);
        assert_eq!(sent(wire, &requests[2]), expected, "{wire}");
        expected.push(said("assistant", "after the compaction"));
        expected.push(said("user", "second"));
        assert_eq!(sent(wire, &requests[3]), expected, "{wire}");
        let log = log(dir);
        let edit = of_type(&log, "edit")[0];
        assert_eq!(edit["kind"], "compaction");
        let kept = edit["messages"].as_array().unwrap();
        assert!(kept.len() >= 3);
        assert_eq!(kept[1]["content"], "the summary");
        assert!(kept[0]["end"].as_u64().is_some());
        assert!(
            log.iter()
                .any(|r| r["type"] == "edit" && r["kind"] == "compaction")
        );
        // The summary's thinking came after history the compaction removed,
        // so it is no longer sent, and each request after says so.
        let claude = wire == "anthropic_messages";
        let expected = if claude { [0, 0, 1, 1] } else { [0; 4] };
        assert_eq!(unsent(dir), expected, "{wire}");
    }
}

#[test]
fn a_failed_compaction_changes_nothing_and_pauses_the_turn() {
    let wire = "chat_completions";
    let calls = json!([call(0, "call-1", "echo tool-output")]);
    let replies = vec![
        reported(wire, &stream(wire, Some(calls)), 10000),
        error_reply("400 Bad Request"),
        answer(wire, "after the failure"),
    ];
    let (tmp, peer) = fixture(replies, json!({"compact_threshold":10000}));
    let output = run(tmp.path(), "first");
    assert!(!output.status.success());
    assert_eq!(kinds(&output, "compacting"), 1);
    let compacted = stdout(&output);
    assert!(
        compacted.contains(&failed_compaction("HttpStatus")),
        "{compacted}"
    );
    let requests = peer.stop();
    assert_eq!(requests.len(), 2);
    // Without a `compact` snippet the built-in prompt is sent; the failure left the
    // conversation as it was.
    assert_eq!(last_sent(wire, &requests[1]), COMPACT);
    assert!(of_type(&log(tmp.path()), "edit").is_empty());
}

#[test]
fn an_unusable_summary_preserves_history_and_pauses_automatic_work() {
    for wire in WIRES {
        let empty = stream(wire, None).replace("\"finished\"", "\" \"");
        // The empty summary is retried until no retry is left.
        let mut replies = vec![work(wire, "work")];
        replies.extend(vec![reported(wire, &empty, 10000); 1 + RETRIES]);
        replies.push(answer(wire, "continued"));
        let (tmp, peer) = fixture(replies, json!({"wire":wire,"compact_threshold":10000}));
        let output = run(tmp.path(), "work");
        assert!(!output.status.success());
        let stdout = stdout(&output);
        assert!(
            stdout.contains(&failed_compaction("EmptyResponse")),
            "{wire}: {stdout}"
        );
        let requests = peer.stop();
        assert_eq!(requests.len(), 2 + RETRIES);
        assert!(of_type(&log(tmp.path()), "edit").is_empty());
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
    let calls = json!([call(0, "work", "sh -c 'printf x >> counter'")]);
    let replies = [
        reported(wire, &stream(wire, Some(calls)), 10000),
        reported(wire, &events(&summary), 10000),
        // Surplus replies expose an unintended automatic continuation.
        answer(wire, "recovered"),
        answer(wire, "unintended second continuation"),
    ];
    let count = Arc::new(AtomicUsize::new(0));
    let served = Arc::clone(&count);
    let peer = Peer::serve(replies.len(), move |n, stream| {
        served.fetch_add(1, Ordering::SeqCst);
        stream.write_all(&replies[n]).unwrap();
    });
    let (tmp, _) = fixture(
        Vec::new(),
        json!({"endpoint":peer.url,"compact_threshold":10000}),
    );
    let dir = tmp.path();
    let mut command = turned(dir, "work");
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
    let child = crate::forked(
        command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped()),
    );
    let output = lh_testkit::collect(child);
    assert_eq!(output.status.code(), Some(1), "{:?}", output);
    let served = count.load(Ordering::SeqCst);
    assert_eq!(served, 2, "no inference after the write fails");
    assert_eq!(read(dir, "counter"), b"x");
    let session = dir.join("session");
    let persisted = read(dir, "session/conversation.jsonl");
    assert!(persisted.len() < CAP as usize && persisted.ends_with(b"\n"));
    let log = log(dir);
    assert_eq!(log.last().unwrap()["type"], "attempt");
    assert_eq!(of_type(&log, "attempt").len(), 2);
    assert_eq!(log.last().unwrap()["usage"]["prompt_tokens"], 10000);
    assert!(log.iter().all(|r| r["type"] != "edit"));
    assert!(log.iter().any(|r| r["message"]["role"] == "tool"));
    assert!(
        !log.iter()
            .any(|r| r["type"] == "edit" || r["type"] == "done")
    );
    let history = || {
        let flag = ::lh_host::cancel::Flag::new(false);
        ::lh_host::session::history(&session, &flag).unwrap()
    };
    let failed = history();
    assert!(
        failed.open && !failed.torn,
        "failed work is not persisted as Done"
    );
    assert!(
        failed
            .messages
            .iter()
            .all(|message| message.prompt.is_none())
    );
    assert!(!String::from_utf8_lossy(&persisted).contains("summary-that-cannot-be-logged"));
    let events: Vec<Value> = (stdout(&output).lines())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let compacted = events.iter().find(|e| e["type"] == "compacted");
    let compacted = compacted.expect("a failed write must end compaction activity");
    assert_eq!(compacted["error"], "IoError");
    let detail = compacted["detail"].as_str().unwrap();
    assert!(
        detail.contains(&format!("os error {}", libc::EFBIG)),
        "{compacted}"
    );
    let done = events.iter().find(|e| e["type"] == "done").unwrap();
    assert_eq!(done["error"], "IoError");
    assert_eq!(done["detail"], compacted["detail"]);
    // Reopening is like an interrupted turn, not an automatic repair or
    // replay: the written compaction prompt remains, followed by NEW work.
    let mut config = config_of(dir);
    config["profiles"]["fixture"]
        .as_object_mut()
        .unwrap()
        .remove("compact_threshold");
    write(&dir.join("config"), config);
    lh_testkit::succeeded(&run(dir, "new work"));
    let requests = peer.stop();
    assert_eq!(requests.len(), 3);
    assert_eq!(last_sent(wire, &requests[1]), COMPACT);
    let resumed = sent(wire, &requests[2]);
    assert_eq!(resumed.last(), Some(&said("user", "new work")));
    assert!(!resumed.iter().any(|(_, text)| text == COMPACT));
    assert_eq!(read(dir, "counter"), b"x");
    let recovered = history();
    assert!(!recovered.open && !recovered.torn);
}

#[test]
fn a_summary_retry_preserves_the_request_frame_and_attempt_accounting() {
    for wire in WIRES {
        let replies = vec![
            work(wire, "work"),
            error_reply("503 Service Unavailable"),
            answer(wire, "summary after retry"),
            answer(wire, "continued"),
        ];
        let (tmp, peer) = fixture(replies, json!({"wire":wire,"compact_threshold":10000}));
        lh_testkit::succeeded(&run(tmp.path(), "work"));
        let requests = peer.finish();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[1].body, requests[2].body, "{wire}");
        assert_prefix_stable(wire, &requests[..2]);
        let log = log(tmp.path());
        let attempts = of_type(&log, "attempt");
        let numbers: Vec<_> = attempts
            .iter()
            .map(|r| r["attempt"].as_u64().unwrap())
            .collect();
        assert_eq!(numbers, [1, 1, 2, 1]);
        assert_eq!(attempts[1]["error"], "HttpStatus");
        assert!((500..1000).contains(&attempts[1]["retry_ms"].as_u64().unwrap()));
        assert_eq!(attempts.iter().filter(|r| !r["usage"].is_null()).count(), 3);
    }
}

/// A rejected summary must not execute even an allowed call, including one
/// before an unanswerable approval whose rollback could hide its effects.
#[test]
fn a_compaction_never_executes_a_summary_tool_call() {
    for (wire, asks) in WIRES
        .iter()
        .flat_map(|wire| [(*wire, false), (*wire, true)])
    {
        let effect = "sh -c 'printf side-effect > summary-marker'";
        let mut calls = vec![call(0, "summary-effect", effect)];
        if asks {
            calls.push(call(1, "summary-approval", "needs-approval"));
        }
        let replies = vec![
            work(wire, "work"),
            reported(wire, &stream(wire, Some(json!(calls))), 10000),
            answer(wire, "after rejection"),
            // A surplus reply lets unintended summary continuation finish,
            // so execution is diagnosed without waiting for a missing reply.
            answer(wire, "after old summary"),
        ];
        let (tmp, peer) = fixture(replies, json!({"wire":wire,"compact_threshold":10000}));
        let output = run(tmp.path(), "work");
        assert!(!output.status.success());
        let stdout = stdout(&output);
        let ran = tmp.path().join("summary-marker").exists();
        assert!(!ran, "{wire}, asks={asks}: {stdout}");
        assert!(
            stdout.contains(&failed_compaction("SummaryToolCall")),
            "{stdout}"
        );
        let log = log(tmp.path());
        let attempts = of_type(&log, "attempt");
        assert_eq!(attempts.len(), 2);
        assert!(of_type(&log, "edit").is_empty());
        let logged = serde_json::to_string(&log).unwrap();
        assert!(!logged.contains("summary-effect"));
        assert!(!logged.contains("summary-approval"));
        // Request accounting survives even though its unusable reply does not.
        assert!(
            attempts
                .iter()
                .all(|r| r["usage"]["prompt_tokens"] == 10000)
        );
        let mut requests = peer.stop();
        assert_eq!(requests.len(), 2, "{wire}");
        let summary = requests.remove(1);
        assert_eq!(last_sent(wire, &summary), COMPACT);
        assert_eq!(requests.len(), 1);
    }
}

/// A compaction that failed on its own is not sent again after the next
/// batch of the same turn, though the context is still past the threshold.
#[test]
fn a_failed_automatic_compaction_is_not_retried_in_the_same_turn() {
    let wire = "chat_completions";
    let replies = vec![
        work(wire, "work"),
        // The summary asks for a tool: the compaction fails on its own.
        work(wire, "summary"),
        work(wire, "more"),
        answer(wire, "done"),
        // A surplus reply lets a second compaction finish, so it is counted
        // rather than waited for.
        answer(wire, "surplus"),
    ];
    let (tmp, peer) = fixture(replies, json!({"wire":wire,"compact_threshold":10000}));
    let output = run(tmp.path(), "work");
    assert!(!output.status.success());
    let stdout = stdout(&output);
    let compactions = stdout.matches(r#""type":"compacted""#).count();
    assert_eq!(compactions, 1, "{stdout}");
    let requests = peer.stop();
    let summaries = (requests.iter())
        .filter(|request| last_sent(wire, request) == COMPACT)
        .count();
    assert_eq!(summaries, 1);
    assert_eq!(requests.len(), 2);
}
fn run_at(dir: &Path, session: &str, prompt: &str, args: &[&str]) -> Output {
    lh_testkit::output(lh(dir).args(turn("config", session, prompt)).args(args))
}
#[test]
fn a_scripted_run_names_its_session_like_the_ui_does() {
    let wire = "chat_completions";
    let (tmp, peer) = fixture(vec![answer(wire, "done")], json!({}));
    let dir = tmp.path();
    lh_testkit::succeeded(&run_with(dir, "p", &["--name", "parser"]));
    // The settings carry it.
    let name = || of_type(&log(dir), "settings").pop().unwrap()["name"].clone();
    assert_eq!(name(), "parser");
    // A run that fails, at a changed endpoint not yet applied, keeps the name.
    let endpoint = format!("{}/elsewhere", peer.url);
    configure(dir, json!({"endpoint": endpoint, "model": "fixture"}));
    let mismatched = run_with(dir, "p", &["--name", "renamed"]);
    assert!(!mismatched.status.success());
    assert_eq!(name(), "parser");
    // The name is a label, never sent: the request holds the prompt alone.
    let requests = peer.finish();
    assert_eq!(sent(wire, &requests[0]).pop().unwrap(), said("user", "p"));
    // The grammar refuses a bad name before any turn runs, so nothing is
    // created and nothing is spent.
    let (tmp, peer) = fixture(vec![], json!({}));
    let bad = run_with(tmp.path(), "p", &["--name", "bad\u{7}name"]);
    assert_eq!(
        bad.status.code(),
        Some(2),
        "an invalid name is a grammar error"
    );
    assert!(!tmp.path().join("session").exists(), "nothing was written");
    assert!(peer.finish().is_empty(), "nothing was sent");
}

/// A script resumes a session by id, as the UI's `Resume:` line does: as
/// created, in capitals (exact first, then folded), with a leading `~/` as the
/// home directory, which lh sets to the test's.
#[test]
fn a_session_id_is_found_as_typed_and_a_home_path_expands() {
    let wire = "chat_completions";
    let texts = ["first", "second", "third", "fourth", "fifth", "sixth"];
    let (tmp, peer) = fixture(texts.map(|text| answer(wire, text)).into(), json!({}));
    let dir = tmp.path();
    // Sessions under the sessions root, named as the UI would. The first
    // turn opens each by its directory, the way `/new` does.
    let sessions = dir.join("state/lh/sessions");
    lh_host::file::create_dir(&sessions).unwrap();
    // An older id, then a new session's id of 8 characters.
    let (old, id) = ("a0cov4qv772CJn9K6RvxzA_ZATnaVtF-trHaYsTU_dY", "k7m2x9qd");
    for (session, prompt) in [
        (sessions.join(old).to_str().unwrap(), "one"),
        (old, "two"),
        (sessions.join(id).to_str().unwrap(), "three"),
        (id, "four"),
        ("K7M2X9QD", "five"),
        ("~/s", "six"),
    ] {
        lh_testkit::succeeded(&run_at(dir, session, prompt, &[]));
    }
    assert!(dir.join("s/conversation.jsonl").is_file());
    let requests = peer.finish();
    assert_eq!(requests.len(), 6);
    for (n, answer) in [(1, "first"), (4, "third")] {
        let sent = sent(wire, &requests[n]);
        let continued = sent.contains(&said("assistant", answer));
        assert!(continued, "request {n} continued the session by id");
        assert!(!sent.contains(&said("assistant", "second")), "{n}");
    }
    assert_eq!(sent(wire, &requests[1]).pop().unwrap(), said("user", "two"));
    // An unknown id fails without creating anything.
    let missing = run_at(dir, "nope", "x", &[]);
    assert_eq!(missing.status.code(), Some(1));
    let err = stderr(&missing);
    assert!(
        err.contains("UnknownSession") && err.contains("/nope"),
        "{err}"
    );
    // Without a HOME, `~/` is refused before anything is read or written.
    let mut no_home = lh(dir);
    no_home.env_remove("HOME");
    let refused = lh_testkit::output(no_home.args(turn("config", "~/t", "x")));
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        stderr(&refused).contains("HomeUnavailable"),
        "{}",
        stderr(&refused)
    );
    assert!(!dir.join("t").exists(), "nothing was created");
}

#[test]
fn a_chat_only_turn_compacts_at_the_next_prompt_without_losing_it() {
    for wire in WIRES {
        // No tool call at all: each reply ends its turn, so nothing but the
        // threshold can start a compaction.
        let replies = vec![
            reported(wire, &stream(wire, None), 10000),
            answer(wire, "the summary"),
            answer(wire, "second answer"),
        ];
        let (tmp, peer) = fixture(replies, json!({"wire":wire,"compact_threshold":10000}));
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
        let output = stdout(&second);
        let answered = output.contains(r#""content":"second answer""#);
        assert!(answered, "the user is answered, not summarized: {output}");
        let requests = peer.finish();
        assert_eq!(requests.len(), 3, "{wire}");
        // The compaction request is the first turn's reply, results, and the
        // summary prompt; the user's second prompt follows the edit.
        let compaction = sent(wire, &requests[1]).pop().unwrap();
        assert_eq!(compaction, said("user", COMPACT), "{wire}");
        let mut expected = sent(wire, &requests[0])[..1].to_vec();
        expected.push(checkpoint("the summary"));
        let prior = sent(wire, &requests[1]);
        expected.extend_from_slice(&prior[1..prior.len() - 1]);
        expected.push(said("user", "second"));
        assert_eq!(sent(wire, &requests[2]), expected, "{wire}");
        let log = log(tmp.path());
        let has = |key: &str, value: &str| log.iter().any(|r| r["message"][key] == value);
        assert!(
            log.iter()
                .any(|r| r["type"] == "edit" && r["kind"] == "compaction"),
            "{wire}"
        );
        // The user's prompt survives the edit that dropped the first request.
        assert!(has("content", "second"), "{wire}");
        let resumed = has("prompt", "resume");
        assert!(
            !resumed,
            "the user's own prompt asks it, so no resume prompt is sent: {wire}"
        );
    }
}

fn attempt_event(output: &Output) -> Value {
    let out = stdout(output);
    let mut events = out
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap());
    events.find(|event| event["type"] == "attempt").unwrap()
}
/// A reply whose answer arrives in one burst measured no rate: the span times
/// buffering, not the model, so decode is null rather than absurdly fast.
#[test]
fn a_burst_of_output_is_not_a_measured_decode_rate() {
    use std::{io::Write, net::TcpListener, thread};
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (tmp, _) = fixture(Vec::new(), json!({"endpoint":endpoint}));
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
        // Hold the whole answer back, then hand it over at once: this is what
        // a provider that flushed after server-side reasoning looks like.
        lh_testkit::advance(&dir, Duration::from_secs(2));
        let _ = socket.write_all(format!("{}{body}", streaming(body.len())).as_bytes());
    });
    let output = run_in(tmp.path());
    lh_testkit::succeeded(&output);
    lh_testkit::joined(serving);
    let attempt = attempt_event(&output);
    let decode = &attempt["speed"]["decode"];
    assert_eq!(
        decode,
        &Value::Null,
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
    assert_eq!(
        attempt_event(&output)["timings"],
        json!({"encode":{"tokens":100,"ms":125,"measured":false},
            "decode":{"tokens":9,"ms":200,"measured":false}})
    );
    peer.finish();
}

#[test]
fn a_text_run_prints_only_the_final_reply() {
    let progress = json!({"content":"looking first","tool_calls":[call(0, "one", "echo seen")]});
    let first =
        events(&[json!({"choices":[{"index":0,"delta":progress,"finish_reason":"tool_calls"}]})])
            + "data: [DONE]\n\n";
    let (tmp, peer) = fixture(vec![response(&first), response(&chat(None))], json!({}));
    let args = turn("config", "./s", "go");
    let output = lh_testkit::output(lh(tmp.path()).args(&args[..7]));
    lh_testkit::succeeded(&output);
    // The reply that called a tool and the command's output are progress: the
    // log has them, stdout has the answer alone, and stderr nothing to act on.
    assert_eq!(stdout(&output), "finished\n");
    let stderr = stderr(&output);
    assert!(
        !stderr.contains("started") && !stderr.contains("seen"),
        "{stderr}"
    );
    let log = fs::read_to_string(tmp.path().join("s/conversation.jsonl")).unwrap();
    assert!(log.contains("looking first"));
    assert_eq!(peer.finish().len(), 2);
}

#[test]
fn a_run_without_config_uses_the_default_one_or_says_how_to_make_it() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let args = ["run", "--session", "./s", "--prompt", "go"];
    let output = lh_testkit::output(lh(dir).args(args));
    assert_eq!(output.status.code(), Some(1));
    let stderr = stderr(&output);
    let says =
        stderr.contains("create one with: lh init") && stderr.contains("MissingConfiguration");
    assert!(says, "{stderr}");
    assert!(!dir.join("s").exists());
    let peer = Peer::start(vec![response(&chat(None))]);
    let config = json!({"endpoint":peer.url,"model":"fixture","allow_http":true});
    fs::create_dir_all(dir.join("config/lh")).unwrap();
    write(
        &dir.join("config/lh/config.yaml"),
        lh_testkit::config(config),
    );
    let output = lh_testkit::output(lh(dir).args(args));
    lh_testkit::succeeded(&output);
    assert_eq!(stdout(&output), "finished\n");
    let check = ["policy", "check", "shell", "pwd"];
    assert_eq!(
        lh_testkit::output(lh(dir).args(check)).status.code(),
        Some(4)
    );
    peer.finish();
}

fn gone(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    lh_testkit::until(|| unsafe { libc::kill(pid, 0) } != 0)
}

/// Writes `dir/config`: profile `lead`, the default, may start `worker`
/// children, and each talks to its own peer. Both add fields to each profile.
fn team(dir: &Path, (lead, worker): (&Peer, &Peer), (more, extra): (Value, Value)) {
    // A team's commands run through the POSIX shell, as `configure` says.
    let shell = lh_testkit::sh();
    let mut config = json!({"default":"lead","allow_http":true,
        "policy":{"shell":"allow","agent":"allow"},
        "profiles":{
            "lead":{"endpoint":lead.url,"model":"lead-model","agents":["worker"],
                "shell":shell},
            "worker":{"endpoint":worker.url,"model":"worker-model","shell":shell}}});
    for (profile, fields) in [("lead", more), ("worker", extra)] {
        for (key, value) in fields.as_object().unwrap() {
            config["profiles"][profile][key] = value.clone();
        }
    }
    write(&dir.join("config"), config);
}
fn agent(index: usize, id: &str, arguments: Value) -> Value {
    tool_call(index, id, "agent", arguments)
}
/// The lead's reply that starts child `w` as call `send` and waits for it.
fn delegate() -> Vec<u8> {
    let start = json!({"name":"w","profile":"worker","prompt":"look"});
    let calls = json!([
        agent(0, "send", start),
        agent(1, "wait", json!({"wait":["w"]}))
    ]);
    response(&chat(Some(calls)))
}
fn calling(id: &str, command: &str) -> Vec<u8> {
    response(&chat(Some(json!([call(0, id, command)]))))
}
fn finished() -> Vec<u8> {
    response(&chat(None))
}
fn hold(dir: &Path) -> String {
    let go = dir.join("go");
    format!("sh -c 'until [ -e {} ]; do sleep 0.01; done'", go.display())
}
fn until(what: &str, done: impl Fn() -> bool) {
    assert!(lh_testkit::until(done), "{what} never came");
}
fn logs(dir: &Path, text: &str) -> bool {
    lh_testkit::until(|| fs::read_to_string(log_path(dir)).is_ok_and(|log| log.contains(text)))
}
fn spawned(dir: &Path, prompt: &str) -> std::process::Child {
    (turned(dir, prompt))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap()
}
fn child_log(dir: &Path, name: &str) -> Vec<Value> {
    records(&dir.join(format!("session/agents/{name}/conversation.jsonl")))
}

/// A child runs with its own profile and policy, and wait gives its answer;
/// it keeps its name and profile across turns.
#[test]
fn a_child_runs_with_its_own_profile_and_policy_and_wait_gives_its_answer() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let others = json!([
        agent(0, "W", json!({"name":"W","profile":"worker","prompt":"x"})),
        agent(
            1,
            "wrong",
            json!({"name":"w","profile":"lead","prompt":"x"})
        ),
        agent(2, "again", json!({"name":"w","prompt":"again"})),
        agent(3, "wait2", json!({"wait":["w"]})),
    ]);
    let replies = vec![
        delegate(),
        finished(),
        response(&chat(Some(others))),
        finished(),
    ];
    let lead = Peer::start(replies);
    let worker = Peer::start(vec![calling("pwd", "pwd"), finished(), finished()]);
    // A hidden profile still starts as a child.
    let deny = json!({"policy":{"shell":"deny"},"hidden":true});
    team(dir, (&lead, &worker), (json!({}), deny));
    lh_testkit::succeeded(&run(dir, "delegate"));
    lh_testkit::succeeded(&run(dir, "more"));
    let (lead, worker) = (lead.finish(), worker.finish());
    assert_eq!(worker.len(), 3);
    assert_eq!(body(&lead[0])["model"], "lead-model");
    assert_eq!(body(&worker[0])["model"], "worker-model");
    assert!(declared(&lead[0]).contains(&"agent".to_owned()));
    // The worker may start no children, and its own rule denies the
    // command the lead's rules allow.
    assert!(!declared(&worker[0]).contains(&"agent".to_owned()));
    let denied = tool_result(&worker[1], "pwd");
    assert!(denied.starts_with("not run: denied by policy"), "{denied}");
    let says = |n: usize, id: &str, text: &str| {
        let result = tool_result(&lead[n], id);
        assert!(result.contains(text), "{result}");
    };
    says(1, "send", "w (worker) is on it");
    says(1, "wait", "w (worker): done · 1 turn");
    says(1, "wait", "finished");
    says(3, "W", "differs only in case from w: use w");
    says(3, "wrong", "w runs profile \"worker\": leave profile out");
    says(3, "again", "w (worker) is on it");
    says(3, "wait2", "w (worker): done · 2 turns");
    // The parent logs whom it sent; the child keeps its own session. Only
    // `w` was started: each message logs it under its own name.
    let log = log(dir);
    let children = of_type(&log, "child");
    assert_eq!(children.len(), 2, "{children:?}");
    let child = (&children[0]["name"], &children[0]["profile"]);
    assert_eq!(child, (&json!("w"), &json!("worker")));
    assert_eq!(children[0]["dispatch"]["tool_call_id"], "send");
    assert!(
        children
            .iter()
            .all(|r| r["name"] == "w" && r["profile"] == "worker")
    );
    let child = child_log(dir, "w");
    assert_eq!(of_type(&child, "settings")[0]["profile"], "worker");
}

#[test]
fn a_wait_returns_when_one_child_is_done_and_leaves_the_rest_running() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let calls = json!([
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
    ]);
    let stop = json!([agent(0, "stop-b", json!({"name":"b","stop":true}))]);
    let lead = Peer::start(vec![
        response(&chat(Some(calls))),
        // What the model does with the answer: it acts on `a` and stops `b`.
        response(&chat(Some(stop))),
        finished(),
    ]);
    let first = Peer::start(vec![calling("go", "true"), finished()]);
    // The second child holds until a file that never comes, so it still runs
    // when its sibling is done.
    let second = Peer::start(vec![calling("hold", &hold(dir)), finished()]);
    let shell = lh_testkit::sh();
    write(
        &dir.join("config"),
        json!({
            "default": "lead",
            "allow_http": true,
            "policy": {"shell": "allow", "agent": "allow"},
            "profiles": {
                "lead": {"endpoint": lead.url, "model": "lead-model",
                    "agents": ["a", "b"], "shell": shell},
                "a": {"endpoint": first.url, "model": "a-model", "shell": shell},
                "b": {"endpoint": second.url, "model": "b-model", "shell": shell},
            }
        }),
    );
    lh_testkit::succeeded(&run(dir, "delegate"));
    let lead = lead.finish();
    // The result carries the exit line first, then what the wait says: the wait
    // ended on the child that finished, and named one still running and how to
    // wait for it again.
    let answer = tool_result(&lead[1], "wait");
    for said in [
        "a is done; the others still run",
        "{\"wait\": [\"b\"]}",
        "a (a): done",
        "b (b): running",
    ] {
        assert!(answer.contains(said), "{answer}");
    }
    assert!(tool_result(&lead[2], "stop-b").contains("b stopped"));
    first.finish();
    second.stop();
}

#[test]
fn new_children_inherit_the_parent_shell_and_existing_children_keep_their_own() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let send = |name: &str, prompt: &str, id: &str| {
        let start = json!({"name":name,"profile":"worker","prompt":prompt});
        let wait = agent(1, &format!("wait-{id}"), json!({"wait":[name]}));
        response(&chat(Some(json!([
            agent(0, &format!("send-{id}"), start),
            wait
        ]))))
    };
    let lead = Peer::start(vec![
        send("w", "first child turn", "first"),
        finished(),
        send("w", "existing child turn", "existing"),
        send("fresh", "new child turn", "fresh"),
        finished(),
    ]);
    let worker = Peer::start(probes(&["first", "existing", "fresh"]));
    let keys = (
        json!({"api_key_command":"printf synthetic-lead"}),
        json!({"api_key_command":"printf synthetic-worker"}),
    );
    team(dir, (&lead, &worker), keys);
    let mut config = config_of(dir);
    let inherited = probe("parent-saved");
    config["profiles"]["lead"]["shell"] = lh_testkit::shell(&inherited);
    write(&dir.join("config"), &config);
    lh_testkit::succeeded(&run(dir, "delegate first"));
    let parent_before = read(dir, "session/conversation.jsonl");
    let child_path = dir.join("session/agents/w/conversation.jsonl");
    assert_eq!(child_log(dir, "w")[0]["shell"], inherited);
    let edited = edited_session_header(&fs::read(&child_path).unwrap(), |header| {
        header["shell"] = probe("child-saved");
    });
    fs::write(&child_path, &edited).unwrap();
    for profile in ["lead", "worker"] {
        config["profiles"][profile]["shell"] = lh_testkit::shell(&probe(profile));
    }
    write(&dir.join("config"), config);
    let prompt = "delegate after config and profile edits";
    lh_testkit::succeeded(&run_with(dir, prompt, &["--profile", "lead"]));
    assert!(read(dir, "session/conversation.jsonl").starts_with(&parent_before));
    assert!(fs::read(&child_path).unwrap().starts_with(&edited));
    assert_eq!(child_log(dir, "w")[0]["shell"], probe("child-saved"));
    assert_eq!(child_log(dir, "fresh")[0]["shell"], inherited);
    let (lead, worker) = (lead.stop(), worker.stop());
    assert_eq!((lead.len(), worker.len()), (5, 6));
    for (index, id, name) in [
        (1, "first", "parent-saved"),
        (3, "existing", "child-saved"),
        (5, "fresh", "parent-saved"),
    ] {
        let expected = format!("exit 0\n\n{}", probed(name, "probe"));
        assert_eq!(tool_result(&worker[index], id), expected);
        assert!(worker[index].head.contains("Bearer synthetic-worker"));
    }
    assert!(tool_result(&lead[3], "wait-existing").contains("w (worker): done"));
    assert!(tool_result(&lead[4], "wait-fresh").contains("fresh (worker): done"));
    assert_prefix_stable("chat_completions", &lead);
    // The shell tool names the session's shell: the edit changes the prefix.
    for turn in worker.chunks(2) {
        assert_prefix_stable("chat_completions", turn);
    }
}

#[test]
fn a_child_whose_endpoint_changed_does_not_start_until_applied() {
    let tmp = lh_testkit::tempdir();
    let again = json!({"name":"w","profile":"worker","prompt":"again"});
    let again = response(&chat(Some(json!([agent(0, "again", again)]))));
    let lead = Peer::start(vec![delegate(), finished(), again, finished()]);
    let worker = Peer::start(vec![finished()]);
    team(tmp.path(), (&lead, &worker), (json!({}), json!({})));
    lh_testkit::succeeded(&run(tmp.path(), "delegate"));
    // The worker's profile moves to another endpoint: its child keeps the
    // endpoint of its frame, so the message says it could not start.
    let moved = json!({"endpoint": format!("{}/moved", worker.url)});
    team(tmp.path(), (&lead, &worker), (json!({}), moved));
    lh_testkit::succeeded(&run(tmp.path(), "again"));
    let sent = tool_result(&lead.finish()[3], "again");
    assert!(
        sent.contains("w could not start: EndpointChanged"),
        "{sent}"
    );
}

#[test]
fn a_final_answer_while_children_run_becomes_a_recorded_wait() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let start = json!({"name":"w","profile":"worker","prompt":"look"});
    let send = response(&chat(Some(json!([agent(0, "send", start)]))));
    let lead = Peer::start(vec![send, finished(), finished()]);
    let worker = Peer::start(vec![calling("hold", &hold(dir)), finished()]);
    team(dir, (&lead, &worker), (json!({}), json!({})));
    let mut parent = spawned(dir, "delegate");
    assert!(logs(dir, "lh-wait-1"), "the wait never came");
    fs::write(dir.join("go"), "").unwrap();
    assert_eq!(exited(&mut parent), Some(0));
    let calls: Vec<Value> = (of_type(&log(dir), "message").into_iter())
        .flat_map(|record| record["message"]["tool_calls"].as_array().cloned())
        .flatten()
        .collect();
    let wait = calls.iter().find(|call| call["id"] == "lh-wait-1").unwrap();
    assert_eq!(wait["function"]["arguments"], r#"{"wait":["w"]}"#);
    let answer = tool_result(&lead.finish()[2], "lh-wait-1");
    assert!(answer.contains("w (worker): done"), "{answer}");
    assert_eq!(worker.finish().len(), 2);
}

#[test]
fn automatic_compaction_keeps_a_live_child_outside_the_summary() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let wire = "chat_completions";
    let start = json!({"name":"w","profile":"worker","prompt":"look"});
    let lead = Peer::start(vec![
        reported(wire, &chat(Some(json!([agent(0, "send", start)]))), 10000),
        answer(wire, "the summary"),
        reported(wire, &chat(None), 1),
        reported(wire, &chat(None), 1),
    ]);
    let worker = Peer::start(vec![calling("hold", &hold(dir)), finished()]);
    team(
        dir,
        (&lead, &worker),
        (json!({"compact_threshold":10000}), json!({})),
    );
    let mut parent = spawned(dir, "delegate");
    // Inspect when the parent needs its child's result, before releasing it.
    // Always release/reap it before asserting the compaction's ordering.
    let waiting = logs(dir, "lh-wait-1");
    let before = fs::read_to_string(log_path(dir)).unwrap_or_default();
    fs::write(dir.join("go"), "").unwrap();
    let exit = exited(&mut parent);
    assert!(waiting, "the parent never waited");
    assert_eq!(exit, Some(0));
    let before: Vec<Value> = before
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let at = |test: &dyn Fn(&Value) -> bool| before.iter().position(test);
    let edit =
        at(&|r| r["type"] == "edit").expect("summary finished without waiting for the child");
    assert!(at(&|r| r["message"]["prompt"] == "resume").is_none());
    let wait = at(&|r| r["message"]["tool_calls"][0]["id"] == "lh-wait-1").unwrap();
    assert!(edit < wait);
    let lead = lead.finish();
    assert_eq!(lead.len(), 4);
    assert!(tool_result(&lead[3], "lh-wait-1").contains("w (worker): done"));
    assert_eq!(worker.finish().len(), 2);
}

#[test]
fn a_running_child_shows_status_stops_and_counts_toward_the_cap() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let started = dir.join("started");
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
    let worker = Peer::start(vec![calling("sleep", &command)]);
    let cap = json!({"max_running_agents":1});
    team(dir, (&lead, &worker), (cap, json!({})));
    lh_testkit::succeeded(&run(dir, "delegate"));
    let lead = lead.finish();
    for (n, id, text) in [
        (
            1,
            "b",
            "1 child already running, the most this profile allows",
        ),
        (1, "status", "a (worker): running"),
        (2, "stop", "a stopped"),
        (2, "again", "a is idle: nothing to stop"),
        (2, "after", "a (worker): stopped · 1 turn"),
    ] {
        let result = tool_result(&lead[n], id);
        assert!(result.contains(text), "{result}");
    }
    assert_eq!(child_log(dir, "a").last().unwrap()["error"], "Cancelled");
    assert!(!dir.join("session/agents/b").exists());
    assert_eq!(worker.finish().len(), 1);
}

#[test]
fn a_run_exits_4_when_a_child_needs_an_approval() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let lead = Peer::start(vec![delegate(), finished()]);
    let worker = Peer::start(vec![calling("pwd", "pwd")]);
    // The worker's rules are empty, so its command asks.
    team(dir, (&lead, &worker), (json!({}), json!({"policy":{}})));
    assert_eq!(run(dir, "delegate").status.code(), Some(4));
    let answer = tool_result(&lead.finish()[1], "wait");
    // A session given by path names its child by path, which reopens it.
    let reopen = format!("`lh --session {}`", dir.join("session/agents/w").display());
    let says = format!("w (worker): needs approval: the user can give it in {reopen}");
    assert!(answer.contains(&says), "{answer}");
    assert_eq!(
        child_log(dir, "w").last().unwrap()["outcome"],
        "approval_required"
    );
    assert_eq!(worker.finish().len(), 1);
}

#[test]
fn a_run_that_needs_an_approval_lets_its_children_finish() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let start = json!({"name":"w","profile":"worker","prompt":"look"});
    let send = response(&chat(Some(json!([agent(0, "send", start)]))));
    let lead = Peer::start(vec![send, calling("pwd", "pwd")]);
    let worker = Peer::start(vec![calling("hold", &hold(dir)), finished()]);
    // The lead may start children, but its own command asks.
    let lead_policy = json!({"policy":{"agent":"allow"}});
    team(dir, (&lead, &worker), (lead_policy, json!({})));
    let mut parent = spawned(dir, "delegate");
    until("the ask", || {
        let asked = |line: &str| line.contains(r#""type":"policy""#) && line.contains("pwd");
        fs::read_to_string(log_path(dir)).is_ok_and(|log| log.lines().any(asked))
    });
    // The lead stopped for its approval, but waits for the child, which
    // finishes once let go: its `completed` below is the proof.
    assert_eq!(parent.try_wait().unwrap(), None);
    fs::write(dir.join("go"), "").unwrap();
    assert_eq!(exited(&mut parent), Some(4));
    assert_eq!(child_log(dir, "w").last().unwrap()["outcome"], "completed");
    assert_eq!(worker.finish().len(), 2);
    assert_eq!(lead.finish().len(), 2);
}

/// Two interrupts cancel the linked tree; a hangup only detaches the caller
/// until a terminal cancels the parent and its children. After an explicit
/// cancellation, neither the command nor either turn survives.
#[test]
fn a_hangup_detaches_until_a_terminal_cancels_and_an_interrupt_stops_the_tree() {
    for signal in [libc::SIGHUP, libc::SIGINT] {
        stopped_by(signal);
    }
}
fn stopped_by(signal: libc::c_int) {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let lead = Peer::start(vec![delegate()]);
    let wait = "sh -c 'printf $$ > grandchild; exec sleep 60'";
    let worker = Peer::start(vec![calling("wait", wait)]);
    team(dir, (&lead, &worker), (json!({}), json!({})));
    let mut parent = RunningScript {
        child: spawned(dir, "delegate"),
        root: dir.into(),
    };
    let mut pid = None;
    let started = lh_testkit::until(|| {
        let text = fs::read_to_string(dir.join("grandchild")).unwrap_or_default();
        pid = text.parse::<libc::pid_t>().ok();
        pid.is_some()
    });
    assert!(started, "the grandchild never started");
    let pid = pid.unwrap();
    // SAFETY: signal 0 only probes the command PID reported by this fixture.
    let alive = || unsafe { libc::kill(pid, 0) } == 0;
    // A closed terminal or killed tmux pane hangs up; Ctrl-C interrupts.
    self::signal(&parent.child, signal);
    if signal == libc::SIGINT {
        // A second cancel stops the children the first left running. A
        // different signal is never merged with the first one pending.
        self::signal(&parent.child, libc::SIGTERM);
    }
    assert_eq!(exited(&mut parent.child), Some(130));
    if signal == libc::SIGHUP {
        // The caller exited, but its accepted tree must still be live and
        // pending. HUP is neither permission nor cancellation.
        assert!(alive(), "hangup stopped accepted work");
        for log in ["session", "session/agents/w"] {
            let active = records(&dir.join(log).join("conversation.jsonl"));
            assert!(!of_type(&active, "started").is_empty(), "{log}");
            assert!(of_type(&active, "done").is_empty(), "hangup ended {log}");
        }
        let (config, session) = (dir.join("config"), dir.join("session"));
        let args = [
            "--config",
            config.to_str().unwrap(),
            "--session",
            session.to_str().unwrap(),
        ];
        let mut terminal = crate::tui::Pty::start(dir, &args);
        // The child's own row, with what it does and how long: the parent
        // shows no request of its own while it waits.
        terminal.until("w · tool · ");
        // A child wait is busy but has no model request/activity row; the
        // new real view attached to this exact still-running session.
        assert!(alive());
        // The first cancel ends the parent's wait, never its child; the
        // second stops the child too.
        terminal.send(b"\x03");
        terminal.until("stopping · 1 child still running · cancel again to stop them");
        assert!(alive());
        terminal.send(b"\x03");
        terminal.until("cancelled · ");
        terminal.idle();
        terminal.quit();
    }
    assert!(gone(pid), "the grandchild's command outlived the tree");
    for log in ["session", "session/agents/w"] {
        let last = records(&dir.join(log).join("conversation.jsonl"))
            .pop()
            .unwrap();
        let ended = [&last["type"], &last["error"]];
        assert_eq!(ended, ["done", "Cancelled"], "{log}");
    }
    assert_eq!(lead.finish().len(), 1);
    assert_eq!(worker.finish().len(), 1);
}

#[test]
fn a_child_never_sees_its_own_key_or_the_parents() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let lead = Peer::start(vec![delegate(), finished()]);
    let worker = Peer::start(vec![calling("env", "sh -c 'env'"), finished()]);
    let lead_key = json!({"api_key_command":"printf synthetic-lead-key"});
    let worker_key = json!({"api_key_command":"printf synthetic-worker-key","policy":allow()});
    team(dir, (&lead, &worker), (lead_key, worker_key));
    let mut command = turned(dir, "delegate");
    command.env("LH_TEST_KEPT", "kept");
    lh_testkit::succeeded(&lh_testkit::output(&mut command));
    let (lead, worker) = (lead.finish(), worker.finish());
    // Each profile's requests carry its own key.
    assert!(lead[0].head.contains("Bearer synthetic-lead-key"));
    assert!(worker[0].head.contains("Bearer synthetic-worker-key"));
    // The child's command gets lh's environment whole, and neither key.
    let env = tool_result(&worker[1], "env");
    assert!(
        env.starts_with("exit 0") && env.contains("LH_TEST_KEPT=kept"),
        "{env}"
    );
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
        assert!(dir.join("session/mcp-fake.log").exists(), "{wire}");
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
        lh_testkit::output(&mut command)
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
        lh_testkit::output(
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
    lh_testkit::succeeded(&lh_testkit::output(&mut command));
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
    lh_testkit::succeeded(&lh_testkit::output(&mut run));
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
        dead.starts_with("permanent: ServerFailed") && dead.contains("the MCP server failed"),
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
    let output = lh_testkit::output(command.args(["mcp", "tools", "--config", "config"]));
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let said = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        said.contains("its answer was past the size lh keeps"),
        "{said}"
    );
}

#[test]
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
    lh_testkit::succeeded(&lh_testkit::output(&mut run));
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
    let output = lh_testkit::output(command.args(["mcp", "tools", "--config", "config"]));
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
    let output = lh_testkit::output(command.args(["mcp", "tools", "--config", "config"]));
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
    lh_testkit::succeeded(&lh_testkit::output(&mut run));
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
    lh_testkit::succeeded(&lh_testkit::output(&mut run));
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
        lh_testkit::succeeded(&lh_testkit::output(&mut run));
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

/// Tracing never changes a wire request or a model-visible message.
#[test]
fn tracing_is_local_and_leaves_every_wire_request_unchanged() {
    for wire in WIRES {
        let tmp = lh_testkit::tempdir();
        let dir = tmp.path();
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
            configure(dir, config);
            let output = run(dir, "synthetic-private-prompt");
            lh_testkit::succeeded(&output);
            let on = tracing == Some(true);
            let log = log(dir);
            let traces = of_type(&log, "trace");
            assert_eq!(traces.len(), usize::from(on), "{wire}");
            let done = of_type(&log, "done")[0];
            assert!(done["ended_unix_ms"].is_u64(), "{wire}");
            let printed = (stdout(&output).lines())
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .find(|record| record["type"] == "done");
            assert_eq!(printed.as_ref(), Some(done), "{wire}");
            if on {
                assert!(done["ended_unix_ms"].as_u64().is_some());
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
            fs::rename(dir.join("session"), dir.join(name)).unwrap();
            frames.push(of_type(&log, "frame")[0].clone());
            messages.push(
                of_type(&log, "message")
                    .into_iter()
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
fn completion_ledger_includes_preflight_and_always_records_the_wall_end() {
    use std::io::Write;
    for enabled in [false, true] {
        let tmp = lh_testkit::tempdir();
        let dir = tmp.path().to_owned();
        let peer = Peer::serve(1, move |_, socket| {
            lh_testkit::advance(&dir, Duration::from_millis(700));
            socket.write_all(&finished()).unwrap();
        });
        let dir = tmp.path();
        configure(
            dir,
            json!({"endpoint":peer.url,"model":"fixture","allow_http":true,"tracing":enabled,
                "api_key_command":"printf 5000 > \"$LH_CLOCK\"; printf synthetic-key"}),
        );
        lh_testkit::succeeded(&run(dir, "work"));
        peer.finish();
        let log = log(dir);
        let (started, done) = (of_type(&log, "started")[0], of_type(&log, "done")[0]);
        let start = lh_host::clock::TEST_START_MS;
        assert_eq!(started["at_ms"], start + 5000);
        assert_eq!(done["total_ms"], 5700, "duration still includes preflight");
        assert_eq!(done["ended_unix_ms"], start + 5700);
        assert_eq!(done["by_phase"]["queued"], 5000);
        assert_eq!(done["by_phase"]["requested"], 700);
        let buckets: u64 = done["by_phase"]
            .as_object()
            .unwrap()
            .values()
            .map(|value| value.as_u64().unwrap())
            .sum();
        assert_eq!(buckets, 5700);
    }
}

#[test]
fn tracing_can_toggle_on_resume_and_records_only_rates_for_the_logged_model() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let peer = Peer::start(vec![finished(); 4]);
    let mut previous = Vec::new();
    for (index, enabled) in [false, true, false, true].into_iter().enumerate() {
        let model = if index == 3 {
            "changed-model"
        } else {
            "fixture"
        };
        configure(
            dir,
            json!({"endpoint":peer.url,"model":model,"allow_http":true,"tracing":enabled,
            "cost":{"input_usd_per_million":index + 1,"output_usd_per_million":2}}),
        );
        lh_testkit::succeeded(&run(dir, "continue"));
        let bytes = read(dir, "session/conversation.jsonl");
        assert!(bytes.starts_with(&previous));
        previous = bytes;
    }
    peer.finish();
    let log = log(dir);
    let traces = of_type(&log, "trace");
    assert_eq!(traces.len(), 2);
    assert_eq!(traces[0]["cost"]["input_usd_per_million"], 2.0);
    let unpriced = traces[1]["cost"].is_null();
    assert!(
        unpriced,
        "do not assign the changed model's rates to the old frame"
    );
    assert!(traces[0]["origin"].is_null());
    let completion_times: Vec<_> = (of_type(&log, "done").iter())
        .map(|record| record["ended_unix_ms"].is_u64())
        .collect();
    assert_eq!(completion_times, [true; 4]);
}

#[test]
fn tracing_groups_retries_and_marks_compaction_requests() {
    let retry = b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let calls = chat(Some(json!([call(0, "trace-check", "printf result")])));
    let replies = vec![
        retry.to_vec(),
        reported("chat_completions", &calls, 10000),
        answer("chat_completions", "summary"),
        answer("chat_completions", "finished"),
    ];
    let (tmp, peer) = fixture(replies, json!({"tracing":true,"compact_threshold":10000}));
    lh_testkit::succeeded(&run(tmp.path(), "work"));
    peer.finish();
    let log = log(tmp.path());
    // Logical request groups and purpose already have durable evidence;
    // tracing adds no redundant per-attempt or per-request records.
    let attempts: Vec<_> = (of_type(&log, "attempt").iter())
        .map(|r| r["attempt"].as_u64().unwrap())
        .collect();
    assert_eq!(attempts, [1, 2, 1, 1]);
    assert!(
        log.iter()
            .any(|r| r["type"] == "edit" && r["kind"] == "compaction")
    );
    assert_eq!(of_type(&log, "trace").len(), 1);
}

#[test]
fn child_tracing_is_independent_and_correlates_the_dispatch() {
    for (parent_on, child_on) in [(false, false), (false, true), (true, false), (true, true)] {
        let tmp = lh_testkit::tempdir();
        let dir = tmp.path();
        let start = json!({"name":"w","profile":"worker","prompt":"look"});
        let calls = json!([
            agent(0, "dispatch-1", start),
            agent(1, "wait-1", json!({"wait":["w"]}))
        ]);
        let lead = Peer::start(vec![response(&chat(Some(calls))), finished()]);
        let worker = Peer::start(vec![finished()]);
        let tracing = (json!({"tracing":parent_on}), json!({"tracing":child_on}));
        team(dir, (&lead, &worker), tracing);
        lh_testkit::succeeded(&run(dir, "delegate"));
        let parent_requests = lead.stop();
        let child_requests = worker.stop();
        assert_eq!(parent_requests.len(), 2, "{}", logged(dir));
        assert_eq!(child_requests.len(), 1, "{}", logged(dir));
        for (path, enabled) in [("session", parent_on), ("session/agents/w", child_on)] {
            let log = records(&dir.join(path).join("conversation.jsonl"));
            let traces = of_type(&log, "trace");
            assert_eq!(!traces.is_empty(), enabled);
            let done = of_type(&log, "done")[0];
            assert!(done["ended_unix_ms"].is_u64(), "{path}");
            if !(enabled && path.ends_with("/w")) {
                continue;
            }
            // The dispatch names the end of its durable policy batch,
            // which the child record follows.
            let parent = read(dir, "session/conversation.jsonl");
            let (mut end, mut parent_bytes) = (0, 0);
            for line in parent.split_inclusive(|byte| *byte == b'\n') {
                end += line.len();
                let record: Value = serde_json::from_slice(line).unwrap();
                match record["type"].as_str() {
                    Some("policy") => parent_bytes = end,
                    Some("child") => break,
                    _ => {}
                }
            }
            assert_eq!(
                traces[0]["origin"],
                json!({"turn":1,"tool_call_id":"dispatch-1","parent_bytes":parent_bytes})
            );
        }
    }
}
