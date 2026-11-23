//! Scenario tables: each `tests/scenarios/*.json` names a wire, the
//! provider's replies, the policy, the steps a user takes through `lh run`,
//! and what must follow: the records the session
//! log holds, the requests (each extending the one before for its
//! conversation), the effects of the calls, and the exit codes. The logic
//! lives in the tables; this driver only plays them.
use crate::command::Command;
use crate::lh;
use lh_testkit::{Captured, HANG, Peer, body, call, response, stream};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Child, Output, Stdio},
    sync::mpsc::{Receiver, channel},
};

/// What the key command prints, with the number of the run after a dash.
pub(crate) const KEY: &str = "synthetic-scenario-key";

pub(crate) struct Played {
    pub outputs: Vec<Output>,
    pub requests: Vec<Captured>,
    pub log: Vec<Value>,
    pub dir: lh_testkit::TempDir,
}

// A fuzz worker can play several roots. Retire each owner before its
// directory or worker disappears; process exit need not finish TLS cleanup.
impl Drop for Played {
    fn drop(&mut self) {
        crate::command::stop(self.dir.path());
    }
}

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

fn describe(record: &Value) -> String {
    let field = |name: &str| record[name].as_str().map(str::to_owned);
    match record["type"].as_str().unwrap_or("?") {
        // What the conversation works with, said by nobody.
        "message" if record["message"]["prompt"] == "note" => "note".into(),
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

pub(crate) fn play(name: &str, table: &Value) -> Played {
    let wire = table["wire"]
        .as_str()
        .unwrap_or("chat_completions")
        .to_owned();
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path().to_path_buf();
    let flag = |spec: &Value, name: &str| spec[name].as_bool().unwrap_or(false);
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
            let _ = released.recv_timeout(HANG);
        }
        let _ = stream.write_all(bytes);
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
    let mut base = lh_testkit::profile_wire("fixture", &peer.url, &wire);
    base["model"]["provider"]["allow_http"] = json!(true);
    base["model"]["provider"]["api_key_command"] = json!(key_command);
    if wire == "anthropic_messages" {
        base["model"]["max_tokens"] = 1024.into();
    }
    for (field, value) in table["config"].as_object().into_iter().flatten() {
        base[field] = value.clone();
    }
    for (field, value) in table["profile"].as_object().into_iter().flatten() {
        base[field] = value.clone();
    }
    let mut config = json!({"default": "fixture", "profiles": {"fixture": base}});
    for (name, overrides) in table["profiles"].as_object().into_iter().flatten() {
        let mut profile = config["profiles"]["fixture"].clone();
        for (field, value) in overrides.as_object().unwrap() {
            if field == "model" {
                profile["model"]
                    .as_object_mut()
                    .unwrap()
                    .extend(value.as_object().unwrap().clone());
            } else {
                profile[field] = value.clone();
            }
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
        config["servers"] = json!({"fake": {"command": command}});
        config["profiles"]["fixture"]["mcp"] =
            json!([{"server": "servers/fake", "tools": ["echo"]}]);
    }
    lh_testkit::write(&dir.join("config"), config);

    let mut seen = 0;
    let mut outputs = Vec::new();
    let mut background: Option<Child> = None;
    for (n, step) in table["steps"].as_array().unwrap().iter().enumerate() {
        let context = format!("{name} step {n}");
        if step["run"].is_string() {
            let output = crate::command::output(&mut command(&dir, step, "run"));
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
    let log = lh_testkit::records(&crate::command::path(&dir, "session/conversation.jsonl"));
    if let Some(expected) = table["records"].as_array() {
        let records: Vec<String> = log.iter().map(describe).collect();
        let expected: Vec<&str> = expected.iter().map(|r| r.as_str().unwrap()).collect();
        assert_eq!(records, expected, "{name}: records");
    }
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
    let text =
        fs::read_to_string(crate::command::path(&dir, "session/conversation.jsonl")).unwrap();
    assert!(!text.contains(KEY), "{name}: the key was recorded");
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

// Individual cases keep a behavior gap from hiding unrelated tables.
macro_rules! scenario {
    ($name:ident, $file:literal $(, $gap:literal)?) => {
        #[test]
        $(#[ignore = $gap])?
        fn $name() {
            let table: Value = serde_json::from_str(include_str!(concat!("scenarios/", $file, ".json"))).unwrap();
            play($file, &table);
        }
    };
}
scenario!(prompt_done, "prompt-done");
scenario!(ask_auto_allow, "ask-auto-allow");
scenario!(ask_deny, "ask-deny");
scenario!(mcp_call, "mcp-call");
scenario!(child_spawn_and_wait, "child-spawn-and-wait");
scenario!(cancel_mid_stream, "cancel-mid-stream");
scenario!(
    error_after_decode_keeps_usage,
    "error-after-decode-keeps-usage"
);
scenario!(retry_then_success, "retry-then-success");

/// The fake MCP server the MCP table starts; a plain test run does nothing.
#[test]
fn mcp_server() {
    lh_testkit::mcp_server();
}

#[test]
fn a_played_scenario_reaps_its_owner_before_returning_to_the_runner() {
    let table: Value = serde_json::from_str(include_str!("scenarios/prompt-done.json")).unwrap();
    let played = play("owner-lifetime", &table);
    let socket = played.dir.path().join("daemon/daemon.sock");
    let pid = lh_testkit::runtime_pid(&socket).unwrap();
    drop(played);

    assert_eq!(
        // SAFETY: signal zero only probes the owner PID this fixture just reaped.
        unsafe { libc::kill(pid, 0) },
        -1,
        "the scenario left its daemon behind"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}
