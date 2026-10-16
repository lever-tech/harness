//! A provider that fails at random. Each run must send the requests, log the
//! attempts, and end with the exit code that a model of the retry rules
//! predicts. Its requests must extend one another, it must leak no key and
//! record no provider message, and its session must continue.
mod support;
use serde_json::{Value, json};
use std::{collections::BTreeSet, fs, io::Write, path::Path, sync::Mutex, time::Duration};
use support::{Captured, Peer, Rng, body, call, events, fuzz, lh, named, response, stream};

const KEY: &str = "synthetic-fault-key";
/// The provider's own words: shown as a warning, never recorded.
const SAID: &str = "fault said\nthis";
/// Text in a reply that fails for good: never recorded.
const LOST: &str = "never kept";

/// What the provider does with one request.
#[derive(Clone, Copy, Debug)]
enum Fault {
    /// The text answer, which ends the turn.
    Answer,
    /// A call to `printf x`.
    Call,
    /// An HTTP status, with the provider's message or without, and the
    /// seconds it asks to wait or not: 408, 425, 429, 500, 503, and Claude's
    /// 529 are retried; 400 is not, and 401 runs the key command again once per model
    /// call. The wait counts after 429 and 5xx: a retry waits at least that
    /// long, and a wait longer than the longest retry delay is not retried.
    Status(u16, bool, Option<u64>),
    /// The connection closes before a reply, or after one that is not HTTP.
    Drop,
    /// The reply stops before its end, and the connection closes.
    Cut,
    /// The reply stops before its end, and the server goes silent.
    Stall,
    /// A complete reply with nothing in it: retried.
    Empty,
    /// Calls that cannot be answered, by their ID or their number: retried.
    BadCalls,
    /// An error in the stream: retried.
    Streamed,
    /// A stream that does not parse: final.
    Garbage,
    /// A reply the provider capped, or refused: final.
    Capped,
    Refused,
}
use Fault::*;

impl Fault {
    fn random(rng: &mut Rng) -> Self {
        match rng.below(16) {
            0 => Answer,
            1 | 2 => Call,
            3 | 4 => Status(
                *rng.pick(&[408, 425, 429, 500, 503, 529]),
                rng.chance(50),
                *rng.pick(&[None, Some(0), Some(1), Some(5), Some(30)]),
            ),
            5 => Status(
                *rng.pick(&[400, 401]),
                rng.chance(50),
                *rng.pick(&[None, Some(1)]),
            ),
            6 => Drop,
            7 | 8 => Cut,
            9 => Stall,
            10 => Empty,
            11 => BadCalls,
            12 => Streamed,
            13 => Garbage,
            14 => Capped,
            _ => Refused,
        }
    }
    /// The bytes sent for the `n`th request.
    fn reply(self, rng: &mut Rng, wire: &str, n: usize) -> Vec<u8> {
        let calls = json!([call(0, &format!("call-{n}"), "printf x")]);
        let chat = wire == "chat_completions";
        let claude = wire == "anthropic_messages";
        let created = json!({"type":"response.created","response":{"id":"r"}});
        let started = json!({"type":"message_start","message":{"id":"m","type":"message",
            "role":"assistant","content":[],"usage":{"input_tokens":3,"output_tokens":1}}});
        let stop = |reason: &str| json!({"type":"message_delta","delta":{"stop_reason":reason}});
        // Text the user saw, before the reply went wrong.
        let shown = |end: Value| match wire {
            "chat_completions" => events(&[
                json!({"choices":[{"index":0,"delta":{"content":LOST}}]}),
                end,
            ]),
            "anthropic_messages" => named(&[
                started.clone(),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":LOST}}),
                json!({"type":"content_block_stop","index":0}),
                end,
            ]),
            _ => events(&[
                created.clone(),
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"m","role":"assistant","status":"in_progress","content":[]}}),
                json!({"type":"response.output_text.delta","item_id":"m","output_index":0,"content_index":0,"delta":LOST}),
                end,
            ]),
        };
        let item = |item: Value| {
            let added = json!({"type":"response.output_item.added","output_index":0,"item":item});
            let done = json!({"type":"response.output_item.done","output_index":0,"item":item});
            events(&[
                created.clone(),
                added,
                done,
                json!({"type":"response.completed","response":{"id":"r"}}),
            ])
        };
        match self {
            Answer => response(&stream(wire, None)),
            Call => response(&stream(wire, Some(calls))),
            Status(status, said, wait) => {
                let body = match said {
                    true => json!({"error":{"message":SAID}}).to_string(),
                    false => String::new(),
                };
                let wait = wait.map_or(String::new(), |s| format!("Retry-After: {s}\r\n"));
                format!(
                    "HTTP/1.1 {status} Fault\r\nContent-Type: application/json\r\n{wait}\
                     Request-Id: req-{n}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .into_bytes()
            }
            Drop => rng.pick(&[&b""[..], b"NOT HTTP\r\n\r\n"]).to_vec(),
            Cut | Stall => {
                let calls = rng.chance(50).then_some(calls);
                let body = stream(wire, calls);
                // Never past the line of the event that ends the stream.
                let last = match wire {
                    "chat_completions" => body.rfind("data: {").unwrap(),
                    "anthropic_messages" => body.find(r#""type":"message_stop""#).unwrap(),
                    _ => body.find(r#""type":"response.completed""#).unwrap(),
                };
                let end = last + body[last..].find('\n').unwrap();
                let length = match rng.chance(50) {
                    true => format!("Content-Length: {}\r\n", body.len()),
                    false => String::new(),
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                     Request-Id: req-{n}\r\n{length}Connection: close\r\n\r\n"
                );
                let bytes = [head.as_bytes(), &body.as_bytes()[..rng.below(end)]].concat();
                // Silence may also come before the head is whole.
                let stop = match self {
                    Stall if rng.chance(30) => rng.below(head.len()),
                    _ => bytes.len(),
                };
                bytes[..stop].to_vec()
            }
            // Chat has no empty reply: one that ends before any output.
            Empty if chat => response(&events(&[
                json!({"choices":[{"index":0,"delta":{"role":"assistant"}}]}),
            ])),
            Empty if claude => response(&named(&[
                started,
                stop("end_turn"),
                json!({"type":"message_stop"}),
            ])),
            Empty => response(&events(&[
                created.clone(),
                json!({"type":"response.completed","response":{"id":"r","output":[]}}),
            ])),
            BadCalls if rng.chance(50) => {
                // More calls than one reply may hold.
                let calls = (0..17).map(|i| call(i, &format!("c{i}"), "true")).collect();
                response(&stream(wire, Some(Value::Array(calls))))
            }
            BadCalls if chat || claude => {
                response(&stream(wire, Some(json!([call(0, "", "pwd")]))))
            }
            BadCalls => response(&item(json!({"id":"i","type":"function_call","call_id":"",
                "name":"shell","arguments":"{}","status":"completed"}))),
            Streamed if chat => response(&events(&[json!({"error":{"message":SAID}})])),
            Streamed if claude => response(&named(&[
                started,
                json!({"type":"error","error":{"type":"overloaded_error","message":SAID}}),
            ])),
            Streamed => response(&events(&[
                created.clone(),
                json!({"type":"response.failed","response":{"id":"r","error":{"message":SAID}}}),
            ])),
            Garbage => response(&(shown(json!({})).replace("data: {}", "data: {nope"))),
            Capped if chat => response(
                &(shown(
                    json!({"choices":[{"index":0,"delta":{},"finish_reason":rng.pick(&["length","content_filter"])}]}),
                ) + "data: [DONE]\n\n"),
            ),
            Capped if claude => response(&shown(stop(rng.pick(&["max_tokens", "pause_turn"])))),
            Capped => response(&shown(
                json!({"type":"response.incomplete","response":{"id":"r"}}),
            )),
            Refused if chat => response(
                &(events(&[json!({"choices":[{"index":0,"delta":{"refusal":LOST}}]})])
                    + "data: [DONE]\n\n"),
            ),
            Refused if claude => response(&shown(stop("refusal"))),
            Refused => response(&item(json!({"id":"m","type":"message","role":"assistant",
                "status":"completed","content":[{"type":"refusal","refusal":LOST}]}))),
        }
    }
}

/// The retry rules, for one attempt: its HTTP status where it is certain,
/// the error it logs where it is certain, its wait before the next attempt,
/// and the key it was sent with.
#[derive(Debug, PartialEq)]
struct Expected<'a> {
    status: Option<u16>,
    error: Option<Option<&'a str>>,
    retry_ms: Option<u64>,
    key: usize,
}

/// What each request should log and send, and the exit code, by the retry
/// rules: a retryable fault repeats the request up to `retry_max` times after
/// `base * 2^n` capped at `ceiling`, or the provider's longer wait if that is
/// within `ceiling`; the first 401 repeats it at once with a new key, and a
/// call starts a new request with its own retries.
fn predict(faults: &[Fault], wire: &str, retry: [u64; 3]) -> (Vec<Expected<'static>>, i32) {
    let [retry_max, base, ceiling] = retry;
    let (mut retries, mut renewed, mut key) = (0, false, 0);
    let mut attempts = Vec::new();
    for fault in faults {
        let wait = match *fault {
            Status(429 | 500..=599, _, Some(wait)) => wait * 1000,
            _ => 0,
        };
        let (status, error, retryable) = match *fault {
            Answer | Call => (Some(200), Some(None), false),
            Status(status, _, _) => {
                let retryable = matches!(status, 408 | 425 | 429 | 500..=599) && wait <= ceiling;
                (Some(status), Some(Some("HttpStatus")), retryable)
            }
            Drop | Cut | Stall => (None, None, true),
            Empty if wire == "chat_completions" => {
                (Some(200), Some(Some("IncompleteStream")), true)
            }
            Empty => (Some(200), Some(Some("EmptyResponse")), true),
            BadCalls => (Some(200), None, true),
            Streamed => (Some(200), Some(Some("ProviderError")), true),
            Garbage => (Some(200), None, false),
            Capped => (Some(200), Some(Some("IncompleteResponse")), false),
            Refused => (Some(200), Some(Some("ProviderRefusal")), false),
        };
        let renew = matches!(fault, Status(401, ..)) && !renewed;
        let retry_ms = match fault {
            _ if renew => Some(0),
            _ if retryable && retries < retry_max => Some((base << retries).min(ceiling).max(wait)),
            _ => None,
        };
        attempts.push(Expected {
            status,
            error,
            retry_ms,
            key,
        });
        match fault {
            Answer => return (attempts, 0),
            Call => (retries, renewed) = (0, false),
            _ if renew => (renewed, key) = (true, key + 1),
            _ if retry_ms.is_some() => retries += 1,
            _ => return (attempts, 1),
        }
    }
    unreachable!("a run longer than its plan");
}

/// Each request repeats or extends the one before.
fn extends(wire: &str, requests: &[Captured]) {
    let key = match wire {
        "openai_responses" => "input",
        _ => "messages",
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
    let seen = Mutex::new(BTreeSet::new());
    fuzz(32, |rng| {
        let wire = *rng.pick(&["chat_completions", "openai_responses", "anthropic_messages"]);
        // Each setting is left to its default at times: 4 retries after
        // 500 ms, doubling to at most 8 s.
        let retry_max = rng.range(0..=4) as u64;
        let base = *rng.pick(&[1, 500, 20_000]);
        let ceiling = match base {
            500 if rng.chance(50) => 8_000,
            _ => base * rng.range(1..=20) as u64,
        };
        let mut calls = 0;
        let mut faults: Vec<Fault> = (0..64)
            .map(|_| match Fault::random(rng) {
                Call if calls == 3 => Answer,
                fault => {
                    calls += matches!(fault, Call) as usize;
                    fault
                }
            })
            .collect();
        let (expected, code) = predict(&faults, wire, [retry_max, base, ceiling]);
        let count = expected.len();
        // One more request: the next run, which continues the session.
        faults[count] = Answer;
        let faults = &faults[..=count];
        let plan: Vec<_> = (faults.iter().enumerate())
            .map(|(n, fault)| (*fault, fault.reply(rng, wire, n)))
            .collect();
        seen.lock().unwrap().extend(
            faults
                .iter()
                .map(|f| format!("{f:?}").split('(').next().unwrap().to_owned()),
        );
        let tmp = support::tempdir();
        let dir = tmp.path().to_path_buf();
        let peer = Peer::serve(plan.len(), move |n, stream| {
            let (fault, bytes) = &plan[n];
            let _ = stream.write_all(bytes);
            if let Stall = fault {
                support::until_closed(stream, || {
                    support::advance(&dir, Duration::from_millis(250))
                });
            }
        });
        // Each run of the key command prints a new key.
        let counter = tmp.path().join("keys");
        let command = format!(
            "n=$(cat '{0}' 2>/dev/null || echo 0); echo $((n + 1)) > '{0}'; echo {KEY}-$n",
            counter.display()
        );
        let mut config = support::config(json!({"endpoint":peer.url,"model":"fixture",
            "wire":wire,"allow_http":true,"policy":{"shell":{"printf( .*)?":"allow"}},"idle_timeout_ms":1000,
            "api_key_command":command}));
        if wire == "anthropic_messages" {
            config["profiles"]["fixture"]["max_tokens"] = 1024.into();
        }
        for (field, value, default) in [
            ("retry_max", retry_max, 4),
            ("retry_base_ms", base, 500),
            ("retry_max_ms", ceiling, 8_000),
        ] {
            match value != default || rng.chance(50) {
                true => config[field] = json!(value),
                false => drop(config.as_object_mut().unwrap().remove(field)),
            }
        }
        support::write(&tmp.path().join("config"), config);
        let run = |prompt: &str| {
            let mut command = lh(tmp.path());
            let args = [
                "run",
                "--config",
                "config",
                "--session",
                "./session",
                "--json",
            ];
            command.args(args).args(["--prompt", prompt]);
            support::output(&mut command)
        };
        let first = run("fault");
        let stdout = String::from_utf8_lossy(&first.stdout);
        let context = format!(
            "{wire} retry {retry_max} {base} {ceiling} {:?}: {}{stdout}",
            &faults[..count],
            String::from_utf8_lossy(&first.stderr),
        );
        assert_eq!(first.status.code(), Some(code), "{context}");
        let lines: Vec<Value> = (stdout.lines())
            .map(|line| serde_json::from_str(line).expect("a JSON line"))
            .collect();
        let kind = |kind: &str| -> Vec<&Value> {
            lines.iter().filter(|line| line["type"] == kind).collect()
        };
        let attempts = kind("attempt");
        assert_eq!(
            (attempts.len(), kind("done").len()),
            (count, 1),
            "{context}"
        );
        assert_eq!(lines.last().unwrap()["type"], "done", "{context}");
        let again = run("again");
        support::succeeded(&again);
        let requests = peer.stop();
        assert_eq!(requests.len(), count + 1, "{context}");
        extends(wire, &requests);
        // Claude takes no reply to continue from: after a broken stream the
        // same request goes again.
        for (n, fault) in faults[..count].iter().enumerate() {
            if claude_retries(wire, fault, &expected[n]) {
                assert_eq!(requests[n].body, requests[n + 1].body, "{context}");
            }
        }

        // Each attempt is logged as the rules say, and sent with its key in
        // the header its wire uses; Claude sends no Authorization header.
        let key = |r: &Captured| {
            let sent = match wire {
                "anthropic_messages" => {
                    assert!(!r.head.to_ascii_lowercase().contains("authorization"));
                    r.head.split("x-api-key: ").nth(1)
                }
                _ => r.head.split("authorization: Bearer ").nth(1),
            };
            let key = sent.unwrap().split(&format!("{KEY}-")).nth(1).unwrap();
            key.split(|c: char| !c.is_ascii_digit())
                .next()
                .unwrap()
                .parse::<usize>()
                .unwrap()
        };
        for (n, (attempt, expected)) in attempts.iter().zip(&expected).enumerate() {
            let status = attempt["http_status"].as_u64().map(|s| s as u16);
            let error = attempt["error"].as_str();
            let logged = Expected {
                status: expected.status.and(status),
                error: expected.error.and(Some(error)),
                retry_ms: attempt["retry_ms"].as_u64(),
                key: key(&requests[n]),
            };
            assert_eq!(logged, *expected, "attempt {n}: {context}");
            assert_eq!(attempt["attempt"], json!(n + 1 - first_of_call(faults, n)));
            assert_eq!(
                error.is_none(),
                matches!(faults[n], Answer | Call),
                "{context}"
            );
            // A failure after the head names the request: a status, or a
            // stream cut. The detail's parts are whole, so req-1 is not req-10.
            if let Status(..) | Cut = faults[n] {
                let detail = attempt["detail"].as_str().unwrap();
                let id = format!("request id req-{n}");
                assert!(detail.split(" · ").any(|part| part == id), "{detail}");
            }
            // A failed status also names the wait that counts.
            if let Status(status, _, wait) = faults[n] {
                let detail = attempt["detail"].as_str().unwrap();
                match wait.filter(|_| matches!(status, 429 | 500..=599)) {
                    Some(s) => assert!(detail.contains(&format!("retry after {s}s")), "{detail}"),
                    None => assert!(!detail.contains("retry after"), "{detail}"),
                }
            }
        }
        // The next run runs the key command again.
        assert_eq!(key(&requests[count]), expected[count - 1].key + 1);
        // One body, one hash: a fingerprint of 16 hex digits that tells
        // repeats apart from changed requests.
        for (a, x) in attempts.iter().zip(&requests) {
            let hash = a["body_sha256"].as_str().unwrap();
            assert!(hash.len() == 16 && hash.chars().all(|c| c.is_ascii_hexdigit()));
            for (b, y) in attempts.iter().zip(&requests) {
                assert_eq!(x.body == y.body, a["body_sha256"] == b["body_sha256"]);
            }
        }
        // The provider's message is shown once per reply that had one.
        let said = |fault: &Fault| match *fault {
            Status(status, true, _) => Some(format!("provider {status}: fault said this")),
            Streamed => Some("provider: fault said this".into()),
            _ => None,
        };
        let warnings: Vec<_> = kind("warning")
            .into_iter()
            .filter_map(|w| w["content"].as_str().filter(|w| w.starts_with("provider")))
            .collect();
        let said: Vec<_> = faults[..count].iter().filter_map(said).collect();
        assert_eq!(warnings, said, "{context}");
        // The session log holds the same attempts, and never a key, the
        // provider's words, or text from a reply that failed for good.
        let log = support::records(&tmp.path().join("session/conversation.jsonl"));
        let logged: Vec<_> = log
            .iter()
            .filter(|r| r["type"] == "attempt")
            .take(count)
            .collect();
        assert_eq!(logged, attempts, "{context}");
        let outputs = [first.stdout, first.stderr, again.stdout, again.stderr];
        let has =
            |bytes: &Vec<u8>, text: &str| bytes.windows(text.len()).any(|w| w == text.as_bytes());
        assert!(!outputs.iter().any(|bytes| has(bytes, KEY)), "{context}");
        for file in files(&tmp.path().join("session")) {
            for secret in [KEY, "fault said", LOST] {
                assert!(!has(&file, secret), "{secret}: {context}");
            }
        }
    });
    if std::env::var("LH_SEED").is_err() {
        let seen = seen.into_inner().unwrap();
        assert_eq!(seen.len(), 12, "every fault is tried: {seen:?}");
    }
}

fn claude_retries(wire: &str, fault: &Fault, expected: &Expected) -> bool {
    wire == "anthropic_messages" && matches!(fault, Cut | Stall) && expected.retry_ms.is_some()
}
/// The index of the first request of the model call that request `n` is in.
fn first_of_call(faults: &[Fault], n: usize) -> usize {
    (faults[..n].iter().rposition(|f| matches!(f, Call))).map_or(0, |call| call + 1)
}
