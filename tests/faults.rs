//! A provider that fails at random. Each run must send the requests and end
//! with the exit code that a model of the retry rules predicts. Its requests
//! must extend one another, it must leak no key, and its session must continue.
mod support;
use serde_json::{Value, json};
use std::{fs, io::Write, path::Path, time::Duration};
use support::{Captured, Peer, Rng, body, call, fuzz, lh, response, stream};

const KEY: &str = "synthetic-fault-key";

/// What the provider does with one request.
#[derive(Clone, Copy, Debug)]
enum Fault {
    /// The text answer, which ends the turn.
    Answer,
    /// A call to `printf x`.
    Call,
    /// An HTTP status: 408, 429, 500, and 503 are retried; 400 is not, and
    /// 401 runs the key command again once per model call.
    Status(u16),
    /// The connection closes before a reply, or after one that is not HTTP.
    Drop,
    /// The reply stops before its end, and the connection closes.
    Cut,
    /// The reply stops before its end, and the server goes silent.
    Stall,
    /// A stream that does not parse.
    Garbage,
}
impl Fault {
    fn random(rng: &mut Rng) -> Self {
        let kinds = [
            "answer", "call", "call", "retry", "retry", "final", "drop", "cut", "cut", "stall",
            "garbage",
        ];
        match *rng.pick(&kinds) {
            "answer" => Fault::Answer,
            "call" => Fault::Call,
            "retry" => Fault::Status(*rng.pick(&[408, 429, 500, 503])),
            "final" => Fault::Status(*rng.pick(&[400, 401])),
            "drop" => Fault::Drop,
            "cut" => Fault::Cut,
            "stall" => Fault::Stall,
            _ => Fault::Garbage,
        }
    }
    /// The bytes sent for the `n`th request.
    fn reply(self, rng: &mut Rng, wire: &str, n: usize) -> Vec<u8> {
        let calls = json!([call(0, &format!("call-{n}"), "printf x")]);
        match self {
            Fault::Answer => response(&stream(wire, None)),
            Fault::Call => response(&stream(wire, Some(calls))),
            Fault::Status(status) => {
                let body = r#"{"error":{"message":"synthetic"}}"#;
                format!(
                    "HTTP/1.1 {status} Fault\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .into_bytes()
            }
            Fault::Drop => rng.pick(&[&b""[..], b"NOT HTTP\r\n\r\n"]).to_vec(),
            Fault::Cut | Fault::Stall => {
                let calls = rng.chance(50).then_some(calls);
                let body = stream(wire, calls);
                // Never past the line of the event that ends the stream.
                let last = match wire {
                    "chat_completions" => body.rfind("data: {").unwrap(),
                    _ => body.find(r#""type":"response.completed""#).unwrap(),
                };
                let end = last + body[last..].find('\n').unwrap();
                let length = match rng.chance(50) {
                    true => format!("Content-Length: {}\r\n", body.len()),
                    false => String::new(),
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n{length}\
                     Connection: close\r\n\r\n"
                );
                let bytes = [head.as_bytes(), &body.as_bytes()[..rng.below(end)]].concat();
                // Silence may also come before the head is whole.
                let stop = match self {
                    Fault::Stall if rng.chance(30) => rng.below(head.len()),
                    _ => bytes.len(),
                };
                bytes[..stop].to_vec()
            }
            Fault::Garbage => b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                Connection: close\r\n\r\ndata: {nope\n\n"
                .to_vec(),
        }
    }
}

/// How many requests lh sends, and its exit code, by the retry rules: a
/// retryable fault repeats the request up to `retry_max` times, the first 401
/// repeats it with a new key, and a call starts a new request with its own
/// retries.
fn predict(faults: &[Fault], retry_max: usize) -> (usize, i32) {
    let (mut retries, mut renewed) = (0, false);
    for (n, fault) in faults.iter().enumerate() {
        match fault {
            Fault::Answer => return (n + 1, 0),
            Fault::Call => (retries, renewed) = (0, false),
            Fault::Status(401) if !renewed => renewed = true,
            Fault::Status(400 | 401) | Fault::Garbage => return (n + 1, 1),
            _ if retries < retry_max => retries += 1,
            _ => return (n + 1, 1),
        }
    }
    unreachable!("a run longer than its plan");
}

/// Each request repeats or extends the one before.
fn extends(wire: &str, requests: &[Captured]) {
    let key = match wire {
        "chat_completions" => "messages",
        _ => "input",
    };
    for pair in requests.windows(2) {
        let (mut before, mut after) = (body(&pair[0]), body(&pair[1]));
        let (old, new) = (before[key].take(), after[key].take());
        let (old, new) = (old.as_array().unwrap(), new.as_array().unwrap());
        assert!(new.starts_with(old), "{wire}: a request changed the past");
        assert_eq!(before, after, "{wire}");
    }
}

/// Every file in `dir`, and its subdirectories.
fn files(dir: &Path) -> Vec<Vec<u8>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => files.extend(self::files(&path)),
            false => files.push(fs::read(path).unwrap()),
        }
    }
    files
}

#[test]
fn random_provider_faults_end_as_the_retry_rules_say() {
    fuzz(16, |rng| {
        let wire = *rng.pick(&["chat_completions", "openai_responses"]);
        let retry_max = rng.range(0..=3);
        let mut calls = 0;
        let mut faults: Vec<Fault> = (0..64)
            .map(|_| match Fault::random(rng) {
                Fault::Call if calls == 3 => Fault::Answer,
                fault => {
                    calls += matches!(fault, Fault::Call) as usize;
                    fault
                }
            })
            .collect();
        let (count, code) = predict(&faults, retry_max);
        // One more request: the next run, which continues the session.
        faults[count] = Fault::Answer;
        let plan: Vec<_> = (faults.iter().enumerate())
            .take(count + 1)
            .map(|(n, fault)| (*fault, fault.reply(rng, wire, n)))
            .collect();
        let tmp = support::tempdir();
        let dir = tmp.path().to_path_buf();
        let peer = Peer::serve(plan.len(), move |n, stream| {
            let (fault, bytes) = &plan[n];
            let _ = stream.write_all(bytes);
            if let Fault::Stall = fault {
                support::until_closed(stream, || {
                    support::advance(&dir, Duration::from_millis(250))
                });
            }
        });
        let config = json!({"version":1,"endpoint":peer.url,"model":"fixture","wire":wire,
            "allow_http":true,"policy":"policy","retry_max":retry_max,"idle_timeout_ms":1000,
            "api_key_command":"printenv FAULT_KEY"});
        support::write(&tmp.path().join("config"), support::config(config));
        let policy = json!({"version":1,"fallback":"allow","fragments":[]});
        support::write(&tmp.path().join("policy"), policy);
        let run = |prompt: &str| {
            let args = [
                "run",
                "--config",
                "config",
                "--session",
                "session",
                "--json",
            ];
            let mut command = lh(tmp.path());
            command
                .env("FAULT_KEY", KEY)
                .args(args)
                .args(["--prompt", prompt]);
            support::output(&mut command)
        };
        let first = run("fault");
        let stderr = String::from_utf8_lossy(&first.stderr);
        let context = format!(
            "{wire} retry_max {retry_max} {:?}: {stderr}{}",
            &faults[..count],
            String::from_utf8_lossy(&first.stdout)
        );
        assert_eq!(first.status.code(), Some(code), "{context}");
        let lines: Vec<Value> = (String::from_utf8_lossy(&first.stdout).lines())
            .map(|line| serde_json::from_str(line).expect("a JSON line"))
            .collect();
        let kinds = |kind: &str| lines.iter().filter(|line| line["type"] == kind).count();
        assert_eq!((kinds("attempt"), kinds("done")), (count, 1), "{context}");
        assert_eq!(lines.last().unwrap()["type"], "done", "{context}");
        let again = run("again");
        support::succeeded(&again);
        let requests = peer.stop();
        assert_eq!(requests.len(), count + 1, "{context}");
        extends(wire, &requests);
        assert!(
            requests
                .iter()
                .all(|r| r.head.contains(&format!("Bearer {KEY}")))
        );
        let outputs = [first.stdout, first.stderr, again.stdout, again.stderr];
        let leaked = |bytes: &Vec<u8>| bytes.windows(KEY.len()).any(|w| w == KEY.as_bytes());
        assert!(!outputs.iter().any(leaked), "{context}");
        assert!(!files(&tmp.path().join("session")).iter().any(leaked));
    });
}
