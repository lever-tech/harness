//! A provider that fails at random, played as a scenario table. Each run must
//! send the requests, log the attempts, and end with the exit code that a
//! model of the retry rules predicts. Its requests must extend one another,
//! it must leak no key and record no provider message, and its session must
//! continue.
use crate::scenario::{self, KEY};
use lh_testkit::{Captured, Rng, body, call, events, fuzz_parallel, named, response, stream};
use serde_json::{Value, json};
use std::{collections::BTreeSet, fs, path::Path, sync::Mutex};

/// The provider's own words, retained in bounded Attempt detail.
const SAID: &str = "fault said\nthis";
/// Text in a broken reply, which a retry may retain for continuation.
const LOST: &str = "never kept";
/// What the harness says after a reply it keeps but the model did not finish.
const CONTINUED: &str = "stopped before it was complete";

#[derive(Clone, Copy, Debug)]
enum Fault {
    /// The text answer, which ends the turn.
    Answer,
    /// A call to `printf x`.
    Call,
    /// An HTTP status, with the provider's message or without, and the
    /// seconds it asks to wait or not: 408, 425, 429, 500, 503, and Claude's
    /// 529 are retried; 400 is not, nor is a 200 that is JSON, not a stream;
    /// 401 is final, and drops the key: the next request fetches another,
    /// where every other one is sent the key held. The wait counts after 429
    /// and 5xx: a retry waits at least that long, and a wait longer than the
    /// longest retry delay is not retried.
    Status(u16, bool, Option<u64>),
    /// The connection closes before a reply, or after one that is not HTTP.
    Drop,
    /// The reply stops before its end, and the connection closes.
    Cut,
    /// The reply stops before its end, and the server goes silent.
    Stall,
    /// A complete reply with nothing in it: retried. On Chat it carries a
    /// thought, which is gone on from once a call, at once, then final.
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
                *rng.pick(&[200, 400, 401]),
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
    fn reply(self, rng: &mut Rng, wire: &str, n: usize) -> Vec<u8> {
        let calls = json!([call(0, &format!("call-{n}"), "printf x")]);
        let chat = wire == "chat_completions";
        let claude = wire == "anthropic_messages";
        let created = json!({"type":"response.created","response":{"id":"r"}});
        let started = json!({"type":"message_start","message":{"id":"m","type":"message",
            "role":"assistant","content":[],"usage":{"input_tokens":3,"output_tokens":1}}});
        let stop = |reason: &str| json!({"type":"message_delta","delta":{"stop_reason":reason}});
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
            Empty if chat => response(
                &(events(&[
                    json!({"choices":[{"index":0,"delta":{"role":"assistant","content":" ","reasoning":"not an answer"},"finish_reason":"stop"}]}),
                ]) + "data: [DONE]\n\n"),
            ),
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
                &(shown(json!({"choices":[{"index":0,"delta":{},"finish_reason":"length"}]}))
                    + "data: [DONE]\n\n"),
            ),
            Capped if claude => response(&shown(stop(rng.pick(&["max_tokens", "pause_turn"])))),
            Capped => response(&shown(
                json!({"type":"response.incomplete","response":{"id":"r"}}),
            )),
            Refused if chat => response(
                &(if rng.chance(50) {
                    events(&[json!({"choices":[{"index":0,"delta":{"refusal":LOST}}]})])
                } else {
                    shown(
                        json!({"choices":[{"index":0,"delta":{},"finish_reason":"content_filter"}]}),
                    )
                } + "data: [DONE]\n\n"),
            ),
            Refused if claude => response(&shown(stop("refusal"))),
            Refused => response(&item(json!({"id":"m","type":"message","role":"assistant",
                "status":"completed","content":[{"type":"refusal","refusal":LOST}]}))),
        }
    }
}

/// The retry rules, for one attempt: its HTTP status where it is certain,
/// the error it logs where it is certain, its wait before the next attempt,
/// and how many keys were fetched before the one it was sent with.
#[derive(Debug, PartialEq)]
struct Expected<'a> {
    status: Option<u16>,
    error: Option<Option<&'a str>>,
    retry_ms: Option<u64>,
    key: usize,
}

/// A one-second elapsed budget permits one backoff (with jitter), including
/// an exact one-second provider wait. A later stalled attempt exhausts it.
fn predict(faults: &[Fault], wire: &str) -> (Vec<Expected<'static>>, i32) {
    let mut attempt = 0;
    let mut continued = false;
    let mut attempts = Vec::new();
    let mut key = 0;
    for fault in faults {
        // A thought with no answer is gone on from once per call, with no
        // wait and no backoff spent; the second one ends the turn.
        if matches!(fault, Empty) && wire == "chat_completions" {
            let retry_ms = (!continued).then_some(0);
            attempts.push(Expected {
                status: Some(200),
                error: Some(Some("ReasoningOnly")),
                retry_ms,
                key,
            });
            if continued {
                return (attempts, 1);
            }
            continued = true;
            continue;
        }
        let wait = match *fault {
            Status(429 | 500..=599, _, Some(wait)) => wait * 1000,
            _ => 0,
        };
        let (status, error, retryable) = match *fault {
            Answer | Call => (Some(200), Some(None), false),
            Status(status, _, _) => (
                Some(status),
                Some(Some(if status == 200 {
                    "NotEventStream"
                } else {
                    "HttpStatus"
                })),
                matches!(status, 408 | 425 | 429 | 500..=599),
            ),
            Drop | Cut => (None, None, true),
            Stall => (None, None, true),
            Empty => (Some(200), Some(Some("EmptyResponse")), true),
            BadCalls => (Some(200), None, true),
            Garbage => (Some(200), None, false),
            Streamed => (Some(200), Some(Some("ProviderError")), true),
            Capped => (Some(200), Some(Some("IncompleteResponse")), false),
            Refused => (Some(200), Some(Some("ProviderRefusal")), false),
        };
        let retry_ms = if retryable && attempt == 0 && wait <= 1000 {
            Some(wait.max(500))
        } else {
            None
        };
        attempts.push(Expected {
            status,
            error,
            retry_ms,
            key,
        });
        if matches!(fault, Status(401, ..)) {
            key += 1;
        }
        match fault {
            Answer => return (attempts, 0),
            Call => {
                attempt = 0;
                continued = false;
            }
            _ if retry_ms.is_some() => attempt += 1,
            _ => return (attempts, 1),
        }
    }
    unreachable!("a run longer than its plan");
}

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
    fuzz_parallel!(28, |rng| {
        let wire = *rng.pick(&["chat_completions", "openai_responses", "anthropic_messages"]);
        let retry_budget_s = 1;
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
        let (expected, code) = predict(&faults, wire);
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
        let replies: Vec<Value> = (plan.iter())
            .map(|(fault, bytes)| {
                let http = String::from_utf8(bytes.clone()).expect("a text reply");
                json!({"http": http, "stall": matches!(fault, Stall)})
            })
            .collect();
        let table = json!({"wire": wire, "replies": replies,
            "config": {"retry_budget_s":1, "policy":{"shell":{"printf( .*)?":"allow"}}},
            "steps": [{"run": "fault"}, {"run": "again", "exit": 0}]});
        let played = scenario::play(wire, &table);
        let (first, again) = (&played.outputs[0], &played.outputs[1]);
        let tmp = &played.dir;
        let requests = &played.requests;
        let stdout = String::from_utf8_lossy(&first.stdout);
        let context = format!(
            "{wire} retry {retry_budget_s} {:?}: {}{stdout}",
            &faults[..count],
            String::from_utf8_lossy(&first.stderr),
        );
        assert_eq!(first.status.code(), Some(code), "{context}");
        let events = crate::command::printed(first);
        let told: Vec<&Value> = (events.iter())
            .filter(|event| event["type"] == "request")
            .collect();
        // The first run's own records: the second goes on in the same log.
        let end = played.log.iter().position(|line| line["type"] == "done");
        let lines = &played.log[..=end.expect("the first turn ended")];
        let kind = |kind: &str| -> Vec<&Value> {
            lines.iter().filter(|line| line["type"] == kind).collect()
        };
        let attempts = kind("attempt");
        assert_eq!(
            (attempts.len(), kind("done").len()),
            (count, 1),
            "{context}"
        );
        assert_eq!(events.last().unwrap()["type"], "end", "{context}");
        assert_eq!(told.len(), count, "{context}");
        for (told, attempt) in told.iter().zip(&attempts) {
            assert_eq!(told["error"]["name"], attempt["error"], "{context}");
            assert_eq!(told["retry_ms"], attempt["retry_ms"], "{context}");
        }
        assert_eq!(requests.len(), count + 1, "{context}");
        extends(wire, requests);
        // A retried cut or stall goes again as it was when it showed nothing,
        // and otherwise goes on from what it showed, with the note after it.
        for (n, fault) in faults[..count].iter().enumerate() {
            if broken_retry(fault, &expected[n]) && requests[n].body != requests[n + 1].body {
                let said = String::from_utf8_lossy(&requests[n + 1].body);
                assert!(said.contains(CONTINUED), "{context}");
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
                retry_ms: attempt["retry_ms"].as_u64().map(|ms| {
                    if ms != 0 {
                        assert!((500..=1000).contains(&ms), "{context}");
                        if ms == 1000 { 1000 } else { 500 }
                    } else {
                        0
                    }
                }),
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
                assert!(detail.contains(&format!("request req-{n}")), "{detail}");
            }
            if let Status(status, _, wait) = faults[n] {
                let detail = attempt["detail"].as_str().unwrap();
                match wait.filter(|_| matches!(status, 429 | 500..=599)) {
                    Some(s) => assert!(detail.contains(&format!("retry after {s}s")), "{detail}"),
                    None => assert!(!detail.contains("retry after"), "{detail}"),
                }
            }
        }
        let refused = matches!(faults[count - 1], Status(401, ..));
        let next = expected[count - 1].key + usize::from(refused);
        assert_eq!(key(&requests[count]), next, "the next run's key: {context}");
        for (a, x) in attempts.iter().zip(requests) {
            let hash = a["body_sha256"].as_str().unwrap();
            assert!(hash.len() == 16 && hash.chars().all(|c| c.is_ascii_hexdigit()));
            for (b, y) in attempts.iter().zip(requests) {
                assert_eq!(x.body == y.body, a["body_sha256"] == b["body_sha256"]);
            }
        }
        assert!(
            kind("diagnostic").is_empty(),
            "Attempt owns failure details"
        );
        // Attempts and bounded explanations are durable, but keys never are.
        let outputs = [&first.stdout, &first.stderr, &again.stdout, &again.stderr];
        let has =
            |bytes: &[u8], text: &str| bytes.windows(text.len()).any(|w| w == text.as_bytes());
        assert!(!outputs.iter().any(|bytes| has(bytes, KEY)), "{context}");
        for file in files(&crate::command::path(tmp.path(), "session")) {
            assert!(!has(&file, KEY), "{KEY}: {context}");
        }
    });
    if std::env::var("LH_SEED").is_err() {
        let seen = seen.into_inner().unwrap();
        assert_eq!(seen.len(), 12, "every fault is tried: {seen:?}");
    }
}

fn broken_retry(fault: &Fault, expected: &Expected) -> bool {
    matches!(fault, Cut | Stall) && expected.retry_ms.is_some()
}
/// The index of the first request of the model call that request `n` is in.
fn first_of_call(faults: &[Fault], n: usize) -> usize {
    (faults[..n].iter().rposition(|f| matches!(f, Call))).map_or(0, |call| call + 1)
}
