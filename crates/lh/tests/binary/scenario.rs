//! Scenario tables: each `tests/scenarios/*.json` names a wire, the
//! provider's replies, the policy, the steps a user takes through `lh run`,
//! `lh status` and `lh send`, and what must follow: the records the session
//! log holds, the requests (each extending the one before for its
//! conversation), the effects of the calls, and the exit codes. The logic
//! lives in the tables; this driver only plays them.
use crate::lh;
use lh_testkit::{Captured, HANG, Peer, body, call, response, stream};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Child, Command, Output, Stdio},
    sync::mpsc::{Receiver, channel},
    time::Instant,
};

/// What the key command prints, with the number of the run after a dash.
pub(crate) const KEY: &str = "synthetic-scenario-key";

/// What a table's play left: each `run` step's output, the requests, the
/// session log, and the directory it ran in.
pub(crate) struct Played {
    pub outputs: Vec<Output>,
    pub requests: Vec<Captured>,
    pub log: Vec<Value>,
    pub dir: lh_testkit::TempDir,
}

/// The bytes of one reply the table names.
fn reply(wire: &str, spec: &Value) -> Vec<u8> {
    if let Some(http) = spec["http"].as_str() {
        return http.as_bytes().to_vec();
    }
    if let Some(text) = spec["raw"].as_str() {
        return response(text);
    }
    if let Some(status) = spec["status"].as_u64() {
        let body = json!({"error":{"message":"scenario status"}}).to_string();
        let wait = spec["retry_after"]
            .as_u64()
            .map(|s| format!("Retry-After: {s}\r\n"));
        return format!(
            "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            wait.unwrap_or_default(),
            body.len()
        )
        .into_bytes();
    }
    let calls = spec["calls"].as_array().map(|calls| {
        let calls = calls.iter().enumerate();
        let calls = calls.map(|(n, c)| call(n, c[0].as_str().unwrap(), c[1].as_str().unwrap()));
        Value::Array(calls.collect())
    });
    response(&stream(wire, calls))
}

/// One record as the tables name it: its type, and what it says.
fn describe(record: &Value) -> String {
    let field = |name: &str| record[name].as_str().map(str::to_owned);
    match record["type"].as_str().unwrap_or("?") {
        "message" => format!("message:{}", record["message"]["role"].as_str().unwrap()),
        "attempt" => match field("error") {
            Some(error) => format!("attempt:{error}"),
            None => format!("attempt:{}", record["http_status"]),
        },
        "done" => format!("done:{}", field("outcome").or(field("error")).unwrap()),
        "policy" => format!("policy:{}", field("decision").unwrap_or("none".into())),
        "child" => format!("child:{}", field("name").unwrap()),
        kind => kind.to_owned(),
    }
}

/// The requests of each conversation extend one another: a conversation is
/// the requests that share their first two messages.
fn prefix_stable(wire: &str, requests: &[Captured]) {
    let key = if wire == "openai_responses" {
        "input"
    } else {
        "messages"
    };
    let mut groups: Vec<(Value, Vec<Value>)> = Vec::new();
    for request in requests {
        let messages = body(request)[key].as_array().unwrap().clone();
        let head = Value::Array(messages.iter().take(2).cloned().collect());
        match groups.iter_mut().find(|(at, _)| *at == head) {
            Some((_, before)) => {
                assert!(
                    messages.starts_with(before),
                    "{wire}: a request changed the past"
                );
                *before = messages;
            }
            None => groups.push((head, messages)),
        }
    }
}

/// The table's run of `lh`, with its arguments, in `dir`.
fn command(dir: &Path, step: &Value, verb: &str) -> Command {
    let mut command = lh(dir);
    command.args([
        "run",
        "--config",
        "config",
        "--session",
        "./session",
        "--json",
    ]);
    for arg in step["args"].as_array().into_iter().flatten() {
        command.arg(arg.as_str().unwrap());
    }
    command.args(["--prompt", step[verb].as_str().unwrap()]);
    command.stdin(Stdio::null());
    command
}

fn control(dir: &Path, args: &[&str]) -> Value {
    let mut command = lh(dir);
    command
        .args(args)
        .args(["--config", "config"])
        .stdin(Stdio::null());
    let output = lh_testkit::output(&mut command);
    lh_testkit::succeeded(&output);
    serde_json::from_slice(&output.stdout).unwrap()
}

fn exited(output: &Output, expected: &Value, context: &str) {
    let code = expected.as_i64().unwrap_or(0) as i32;
    assert_eq!(
        output.status.code(),
        Some(code),
        "{context}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Plays one table, and checks what it says must follow.
pub(crate) fn play(name: &str, table: &Value) -> Played {
    let wire = table["wire"]
        .as_str()
        .unwrap_or("chat_completions")
        .to_owned();
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path().to_path_buf();
    let flag = |spec: &Value, name: &str| spec[name].as_bool().unwrap_or(false);
    // A spec with `times` stands for that many replies alike.
    let replies: Vec<(Vec<u8>, bool, bool)> = (table["replies"].as_array().unwrap().iter())
        .flat_map(|spec| {
            let one = (reply(&wire, spec), flag(spec, "hold"), flag(spec, "stall"));
            vec![one; spec["times"].as_u64().unwrap_or(1) as usize]
        })
        .collect();
    let (arrived, arrivals) = channel();
    let (release, released): (_, Receiver<()>) = channel();
    let count = replies.len();
    let clock = dir.clone();
    let peer = Peer::serve(count, move |n, stream| {
        let _ = arrived.send(n);
        let (bytes, hold, stall) = &replies[n];
        if *hold {
            // Held until the table releases it, or the client goes away.
            let _ = released.recv_timeout(HANG);
        }
        let _ = stream.write_all(bytes);
        // A reply that stops and goes silent: the client's clock moves on
        // until it gives up and closes.
        if *stall {
            lh_testkit::until_closed(stream, || {
                lh_testkit::advance(&clock, std::time::Duration::from_secs(30))
            });
        }
    });
    let counter = dir.join("keys");
    let key_command = format!(
        "n=$(cat '{0}' 2>/dev/null || echo 0); echo $((n + 1)) > '{0}'; echo {KEY}-$n",
        counter.display()
    );
    let mut config = json!({"endpoint":peer.url,"model":"fixture","wire":wire,
        "allow_http":true,"api_key_command":key_command});
    if wire == "anthropic_messages" {
        config["max_tokens"] = 1024.into();
    }
    for (field, value) in table["config"].as_object().into_iter().flatten() {
        config[field] = value.clone();
    }
    let mut config = lh_testkit::config(config);
    for (field, value) in table["profile"].as_object().into_iter().flatten() {
        config["profiles"]["fixture"][field] = value.clone();
    }
    for (name, overrides) in table["profiles"].as_object().into_iter().flatten() {
        let mut profile = config["profiles"]["fixture"].clone();
        for (field, value) in overrides.as_object().unwrap() {
            profile[field] = value.clone();
        }
        config["profiles"][name] = profile;
    }
    if table["mcp"].as_bool() == Some(true) {
        let command = lh_testkit::mcp_command(
            "scenario::mcp_server",
            &dir.join("mcp-received.jsonl"),
            &lh_testkit::clock(&dir),
            "2025-06-18",
        );
        config["mcp_servers"] = json!({"fake":{"command":command}});
        config["profiles"]["fixture"]["mcp"] = json!(["fake echo"]);
    }
    lh_testkit::write(&dir.join("config"), config);

    let mut seen = 0;
    let mut outputs = Vec::new();
    let mut background: Option<Child> = None;
    for (n, step) in table["steps"].as_array().unwrap().iter().enumerate() {
        let context = format!("{name} step {n}");
        if step["run"].is_string() {
            let output = lh_testkit::output(&mut command(&dir, step, "run"));
            if !step["exit"].is_null() {
                exited(&output, &step["exit"], &context);
            }
            outputs.push(output);
        } else if step["start"].is_string() {
            let mut command = command(&dir, step, "start");
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            background = Some(command.spawn().unwrap());
        } else if let Some(want) = step["arrived"].as_u64() {
            while seen < want {
                arrivals.recv_timeout(HANG).expect(&context);
                seen += 1;
            }
        } else if let Some(text) = step["send"].as_str() {
            let started = Instant::now();
            let status = loop {
                let status = control(&dir, &["status", "--session", "./session"]);
                if status["busy"].as_u64().is_some() || started.elapsed() > HANG {
                    break status;
                }
            };
            let target = status["target"].as_str().expect(&context);
            let accepted = control(&dir, &["send", "--target", target, "--prompt", text]);
            assert_eq!(accepted["type"], "accepted", "{context}");
        } else if step["release"].as_bool() == Some(true) {
            release.send(()).unwrap();
        } else if step["interrupt"].as_bool() == Some(true) {
            let child = background.as_ref().expect(&context);
            // SAFETY: a signal to the child this test started and still holds.
            assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
        } else if !step["exit"].is_null() {
            let child = background.take().expect(&context);
            exited(&child.wait_with_output().unwrap(), &step["exit"], &context);
        } else {
            panic!("{context}: unknown step {step}");
        }
    }
    drop(release);
    let requests = peer.stop();
    if let Some(count) = table["requests"].as_u64() {
        assert_eq!(requests.len() as u64, count, "{name}: requests");
    }
    prefix_stable(&wire, &requests);
    let log = lh_testkit::records(&dir.join("session/conversation.jsonl"));
    if let Some(expected) = table["records"].as_array() {
        let records: Vec<String> = log.iter().map(describe).collect();
        let expected: Vec<&str> = expected.iter().map(|r| r.as_str().unwrap()).collect();
        assert_eq!(records, expected, "{name}: records");
    }
    // The effects of the calls, as the model read them back.
    let results: Vec<String> = (log.iter())
        .filter(|record| record["type"] == "message" && record["message"]["role"] == "tool")
        .map(|record| {
            record["message"]["content"]
                .as_str()
                .unwrap_or("")
                .to_owned()
        })
        .collect();
    for (n, want) in table["results"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let got = results
            .get(n)
            .unwrap_or_else(|| panic!("{name}: result {n} missing"));
        assert!(
            got.contains(want.as_str().unwrap()),
            "{name}: result {n}: {got}"
        );
    }
    // A key never reaches the log.
    let text = fs::read_to_string(dir.join("session/conversation.jsonl")).unwrap();
    assert!(!text.contains(KEY), "{name}: the key was recorded");
    // Which run of the key command each request carried.
    if let Some(keys) = table["keys"].as_array() {
        let sent: Vec<Value> = (requests.iter())
            .map(|request| {
                let key = request.head.split(&format!("{KEY}-")).nth(1).unwrap();
                let digits = key.split(|c: char| !c.is_ascii_digit()).next().unwrap();
                json!(digits.parse::<u64>().unwrap())
            })
            .collect();
        assert_eq!(&sent, keys, "{name}: keys");
    }
    // The files the calls made, or must not have made.
    for (file, made) in table["files"].as_object().into_iter().flatten() {
        assert_eq!(
            dir.join(file).exists(),
            made.as_bool().unwrap(),
            "{name}: {file}"
        );
    }
    if let Some(usage) = table["usage"].as_u64() {
        let attempts = log.iter().filter(|r| r["type"] == "attempt");
        let tokens: u64 = attempts
            .map(|r| r["usage"]["prompt_tokens"].as_u64().unwrap_or(0))
            .sum();
        assert_eq!(tokens, usage, "{name}: usage");
    }
    Played {
        outputs,
        requests,
        log,
        dir: tmp,
    }
}

#[test]
fn scenarios_end_as_their_tables_say() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/scenarios");
    let mut names: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    names.sort();
    assert!(!names.is_empty());
    std::thread::scope(|scope| {
        for path in &names {
            scope.spawn(move || {
                let table: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
                play(&path.file_stem().unwrap().to_string_lossy(), &table);
            });
        }
    });
}

/// The fake MCP server the MCP table starts; a plain test run does nothing.
#[test]
fn mcp_server() {
    lh_testkit::mcp_server();
}
