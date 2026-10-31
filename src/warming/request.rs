//! Replay of one real request, with only its output cap changed. Snapshots
//! contain credentials and conversation bytes: they are transient, never Debug
//! or serialized, and generated output is drained only for accounting.
use lh_core::error::{Error, Fact, Result};
use lh_core::{json, usage::Cost};
use lh_core::{
    record::Frame,
    wire::{self, CacheTtl, Decode, Wire, anthropic, chat, responses},
};
use lh_core::{
    record::{Attempt, Failure, Warm},
    warming::Phase,
};
use lh_host::{
    cancel::{self, Flag},
    config::Config,
    http::{Client, Request},
};
use serde_json::Value;
use std::{
    io::BufReader,
    sync::Arc,
    time::{Duration, Instant},
};

/// A one-token reply needs little output, but encrypted reasoning and terminal
/// accounting still have room. Each SSE event has its wire's separate bound.
const STREAM_LIMIT: usize = 16 * 1024 * 1024;
/// Auxiliary snapshots must not retain inference's 512 MiB body per owner.
const REQUEST_LIMIT: usize = 16 * 1024 * 1024;
const TOTAL_TIMEOUT: Duration = Duration::from_secs(30);

/// Private replay material and the metadata its session owner may schedule.
/// Clones share the potentially large body and the secret headers.
#[derive(Clone)]
pub struct Prepared {
    pub ttl_s: Option<u32>,
    pub cost: Option<Cost>,
    pub explicit_writes: bool,
    pub source: u64,
    /// Filled by the host only from this real request's reported usage.
    pub prompt_tokens: Option<u64>,
    body: Arc<[u8]>,
    headers: Arc<[(String, String)]>,
    endpoint: Arc<str>,
    wire: Wire,
    cache_ttl: Option<CacheTtl>,
    timeout_ms: u32,
    pub(super) sha256: String,
}

/// Snapshot the final real body, after all extra fields have been merged.
/// Unsafe cap aliases or budget-based thinking disable replay, not inference.
pub fn prepare(
    cfg: &Config,
    frame: &Frame,
    body: &[u8],
    mut headers: Vec<(String, String)>,
    source: u64,
) -> Result<Prepared> {
    if body.len() > REQUEST_LIMIT {
        return Err(Error::new("WarmRequestLimit"));
    }
    // Cheap metadata gates precede JSON parsing and any body allocation. A
    // known cheap price is still a snapshot: only the host decides economics.
    if cfg.profile.model != frame.model
        || cfg.profile.endpoint != frame.endpoint
        || cfg.profile.wire != frame.wire
    {
        return Err(Error::new("WarmFrameMismatch"));
    }
    let ttl_s = cfg
        .profile
        .prompt_cache_lifetime(frame)
        .ok_or_else(|| Error::new("WarmCacheLifetimeUnknown"))?;
    let cost = cfg
        .profile
        .cost
        .ok_or_else(|| Error::new("WarmPriceUnavailable"))?;
    let explicit_writes = frame.wire == Wire::AnthropicMessages
        || frame
            .extra_body
            .as_ref()
            .and_then(|extra| extra.get("cache_control"))
            .is_some_and(|cache| cache["type"].as_str() == Some("ephemeral"));
    if !priced(cost, explicit_writes) {
        return Err(Error::new("WarmPriceUnavailable"));
    }
    let mut body = json::value(body)?;
    if body.get("model").and_then(Value::as_str) != Some(frame.model.as_str())
        || body.get("stream").and_then(Value::as_bool) != Some(true)
    {
        return Err(Error::new("InvalidWarmRequest"));
    }
    let cap = match frame.wire {
        Wire::ChatCompletions | Wire::AnthropicMessages => "max_tokens",
        Wire::OpenaiResponses => "max_output_tokens",
    };
    if [
        "max_tokens",
        "max_completion_tokens",
        "max_output_tokens",
        "max_new_tokens",
    ]
    .iter()
    .any(|key| *key != cap && body.get(*key).is_some())
    {
        return Err(Error::new("UnsafeWarmCap"));
    }
    if frame.wire == Wire::AnthropicMessages {
        anthropic::check_warming(&body)?;
    }
    let explicit_writes = frame.wire == Wire::AnthropicMessages
        || body["cache_control"]["type"].as_str() == Some("ephemeral");
    if !priced(cost, explicit_writes) {
        return Err(Error::new("WarmPriceUnavailable"));
    }
    body[cap] = 1.into();
    let body = json::encode(&body, REQUEST_LIMIT).map_err(|_| Error::new("WarmRequestLimit"))?;
    let digest = lh_host::file::sha256(&body);
    let sha256 = lh_core::digest::hex(&digest[..8]);
    // A routing token belongs to Started..Done, not to background traffic.
    // All auth and session/cache-affinity headers otherwise remain verbatim.
    headers.retain(|(name, _)| !name.eq_ignore_ascii_case("x-codex-turn-state"));
    Ok(Prepared {
        ttl_s: Some(ttl_s),
        cost: Some(cost),
        explicit_writes,
        source,
        prompt_tokens: None,
        body: body.into(),
        headers: headers.into(),
        endpoint: frame.endpoint.as_str().into(),
        wire: frame.wire,
        cache_ttl: frame.cache_ttl,
        timeout_ms: lh_config::settings::IDLE_TIMEOUT_S * 1000,
        sha256,
    })
}

/// Prompt size is not known yet. Keep any complete pricing tier, including
/// zero rates; the host selects the actual tier once ordinary usage arrives.
fn priced(cost: Cost, explicit_writes: bool) -> bool {
    let known = |rates: Cost| {
        rates.cache_read_usd_per_million.is_some()
            && (!explicit_writes || rates.cache_write_usd_per_million.is_some())
    };
    cost.valid() && (known(cost.rates(0)) || known(cost.rates(u64::MAX)))
}

/// Exactly one HTTP exchange: no retries, credential commands, generated
/// messages, provider-state replay, or tool execution. The bool confirms a
/// fully framed terminal accounting drain, not the validity of its answer.
pub fn execute(prepared: &Prepared, phase: Phase, client: &Client, flag: &Flag) -> (Warm, bool) {
    let clock = client.clock();
    let started = clock.now();
    let deadline = started + TOTAL_TIMEOUT;
    let mut warm = Warm {
        at_ms: clock.wall_ms(),
        phase,
        source: prepared.source,
        exchange: Attempt {
            attempt: 1,
            body_sha256: prepared.sha256.clone(),
            ..Attempt::default()
        },
    };
    let exchange = &mut warm.exchange;
    let result = match prepared.wire {
        Wire::ChatCompletions => send::<chat::Decoder>(prepared, client, flag, deadline, exchange),
        Wire::OpenaiResponses => {
            send::<responses::Decoder>(prepared, client, flag, deadline, exchange)
        }
        Wire::AnthropicMessages => {
            send::<anthropic::Decoder>(prepared, client, flag, deadline, exchange)
        }
    };
    let result = cancel::check(flag).and(result);
    let result = if clock.now() >= deadline {
        Err(Error::new("RequestTimeout"))
    } else {
        result
    };
    let confirmed = result.is_ok() && exchange.usage.is_some();
    let Failure { error, detail, at } = Failure::of(&result);
    exchange.error = error;
    exchange.detail = detail;
    exchange.at = at;
    exchange.ms = clock
        .since(started)
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX);
    exchange.cost_usd_estimate = exchange
        .usage
        .filter(|usage| !usage.reports_cost())
        .zip(prepared.cost)
        .and_then(|(usage, cost)| usage.estimate(&cost, prepared.cache_ttl));
    (warm, confirmed)
}

fn send<D: Decode + Default>(
    prepared: &Prepared,
    client: &Client,
    flag: &Flag,
    deadline: Instant,
    exchange: &mut Attempt,
) -> Result<()> {
    let request = Request {
        body: &prepared.body,
        headers: &prepared.headers,
        timeout_ms: prepared.timeout_ms,
        deadline: Some(deadline),
        response_limit: STREAM_LIMIT,
        ..Request::default()
    };
    let mut decoder = D::default();
    let result = client
        .post(&prepared.endpoint, request, flag)
        .and_then(|mut response| {
            exchange.http_status = response.status;
            let result = match response.status {
                200 if response.event_stream => {
                    wire::account(&mut decoder, BufReader::new(&mut response))
                }
                200 => Err(Error::new("NotEventStream")),
                status => Err(Error::new("HttpStatus").with(Fact::Status(status))),
            };
            exchange.bytes = response.bytes;
            result
        });
    // A partial stream may have trustworthy input accounting. Record it even
    // on failure, but never turn it into a confirmed refresh or a retry.
    let usage = decoder.usage();
    exchange.usage = usage.as_ref().ok().copied().flatten();
    result.and(usage.map(|_| ()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::conversation::{Message, Role};
    use lh_core::media::Urls;
    use lh_core::wire::{Effort, Target};
    use lh_host::clock::{Clock, TEST_START_MS};
    use lh_testkit::{Peer, TempDir, config, events, tempdir, write};
    use serde_json::json;

    fn fixture(wire: Wire, endpoint: &str) -> (TempDir, Config, Frame, Value) {
        let dir = tempdir();
        let path = dir.path().join("config.yaml");
        let mut settings = config(json!({
            "endpoint": endpoint, "wire": wire, "model": "m", "max_tokens": 8192,
            "cost": {"input_usd_per_million": 4.0, "output_usd_per_million": 20.0,
                "cache_read_usd_per_million": 0.4, "cache_write_usd_per_million": 5.0}
        }));
        settings["profiles"]["fixture"]["prompt_cache"] = json!({"short":300,"long":3600});
        write(&path, settings);
        let cfg = Config::load(&path, None).unwrap();
        let extra = match wire {
            Wire::AnthropicMessages => json!({
                "thinking":{"type":"adaptive","display":"summarized"},
                "metadata":{"user_id":"synthetic-user"}, "temperature":0.7
            }),
            _ => json!({"metadata":{"user_id":"synthetic-user"}, "temperature":0.7}),
        };
        let frame = Frame {
            endpoint: endpoint.into(),
            wire,
            model: "m".into(),
            effort: Some(Effort::High),
            max_tokens: Some(8192),
            instructions: "frozen system instructions".into(),
            tools: vec![json!({"name":"shell","description":"frozen tool schema",
                "parameters":{"type":"object","properties":{"command":{"type":"string"}}}})],
            extra_body: extra.as_object().cloned(),
            cache_ttl: (wire == Wire::AnthropicMessages).then_some(CacheTtl::FiveMinutes),
        };
        let mut body = wire
            .request(
                &Target {
                    endpoint,
                    model: "m",
                    max_tokens: frame.max_tokens,
                    effort: frame.effort,
                    cache_key: "synthetic-session-cache",
                    cache_ttl: CacheTtl::FiveMinutes,
                    ..Target::default()
                },
                frame.tools.clone(),
                &[
                    Message::text(Role::System, frame.instructions.clone()),
                    Message::text(Role::User, "frozen user input".into()),
                ],
                &mut Urls::default(),
                lh_host::file::sha256,
            )
            .unwrap()
            .body;
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        (dir, cfg, frame, body)
    }

    fn headers() -> Vec<(String, String)> {
        vec![
            ("authorization".into(), "Bearer synthetic-secret".into()),
            ("session-id".into(), "synthetic-session-cache".into()),
            (
                "x-opencode-session".into(),
                "synthetic-opencode-cache".into(),
            ),
            ("X-Codex-Turn-State".into(), "synthetic-turn-private".into()),
        ]
    }

    fn prepared(cfg: &Config, frame: &Frame, body: &Value) -> Prepared {
        prepare(
            cfg,
            frame,
            &json::encode(body, lh_core::wire::BODY_LIMIT).unwrap(),
            headers(),
            77,
        )
        .unwrap()
    }

    #[test]
    fn the_final_payload_changes_only_its_cap_and_drops_only_turn_routing() {
        for wire in Wire::ALL {
            let (_dir, mut cfg, frame, mut body) = fixture(wire, "http://127.0.0.1:1");
            if wire == Wire::ChatCompletions {
                body["cache_control"] = json!({"type":"ephemeral","ttl":"1h"});
                body["prompt_cache_key"] = "synthetic-extra-cache-key".into();
            }
            let snapshot = prepared(&cfg, &frame, &body);
            let cap = if wire == Wire::OpenaiResponses {
                "max_output_tokens"
            } else {
                "max_tokens"
            };
            body[cap] = 1.into();
            assert_eq!(json::value(&snapshot.body).unwrap(), body);
            assert_eq!(snapshot.headers.as_ref(), &headers()[..3]);
            assert_eq!(snapshot.ttl_s, Some(300));
            assert_eq!(snapshot.source, 77);
            assert_eq!(snapshot.prompt_tokens, None);
            assert_eq!(snapshot.cost, cfg.profile.cost);
            let cloned = snapshot.clone();
            assert!(Arc::ptr_eq(&cloned.body, &snapshot.body));
            cfg.profile.model = "another-model".into();
            let mismatched = prepare(
                &cfg,
                &frame,
                &serde_json::to_vec(&body).unwrap(),
                headers(),
                77,
            );
            assert_eq!(mismatched.err().unwrap().name(), "WarmFrameMismatch");
        }
    }

    #[test]
    fn unknown_or_invalid_metadata_skips_before_parsing_and_known_cheap_prices_remain() {
        for wire in Wire::ALL {
            let (_dir, cfg, frame, body) = fixture(wire, "http://127.0.0.1:1");
            let mut unknown = cfg.clone();
            unknown.profile.prompt_cache = None;
            assert_eq!(
                prepare(&unknown, &frame, b"not JSON", vec![], 1)
                    .err()
                    .unwrap()
                    .name(),
                "WarmCacheLifetimeUnknown"
            );
            for cost in [
                None,
                cfg.profile.cost.map(|mut cost| {
                    cost.input_usd_per_million = f64::NAN;
                    cost
                }),
                cfg.profile.cost.map(|mut cost| {
                    cost.cache_read_usd_per_million = None;
                    cost
                }),
            ] {
                let mut unknown = cfg.clone();
                unknown.profile.cost = cost;
                assert_eq!(
                    prepare(&unknown, &frame, b"not JSON", vec![], 1)
                        .err()
                        .unwrap()
                        .name(),
                    "WarmPriceUnavailable"
                );
            }
            let mut cheap = cfg.clone();
            cheap.profile.cost = Some(Cost {
                input_usd_per_million: 0.0,
                output_usd_per_million: 0.0,
                cache_read_usd_per_million: Some(0.0),
                cache_write_usd_per_million: Some(0.0),
                above: None,
            });
            assert_eq!(prepared(&cheap, &frame, &body).cost, cheap.profile.cost);
            let large = vec![b' '; REQUEST_LIMIT + 1];
            assert_eq!(
                prepare(&cfg, &frame, &large, vec![], 1)
                    .err()
                    .unwrap()
                    .name(),
                "WarmRequestLimit"
            );
        }
    }

    #[test]
    fn budget_thinking_and_conflicting_cap_aliases_are_never_replayed() {
        for wire in Wire::ALL {
            let (_dir, cfg, frame, body) = fixture(wire, "http://127.0.0.1:1");
            for alias in ["max_completion_tokens", "max_new_tokens"] {
                let mut aliased = body.clone();
                aliased[alias] = 8192.into();
                let result = prepare(
                    &cfg,
                    &frame,
                    &serde_json::to_vec(&aliased).unwrap(),
                    vec![],
                    1,
                );
                assert_eq!(result.err().unwrap().name(), "UnsafeWarmCap");
            }
            let mut aliased = body.clone();
            let other = if wire == Wire::OpenaiResponses {
                "max_tokens"
            } else {
                "max_output_tokens"
            };
            aliased[other] = 8192.into();
            assert!(
                prepare(
                    &cfg,
                    &frame,
                    &serde_json::to_vec(&aliased).unwrap(),
                    vec![],
                    1
                )
                .is_err()
            );
            if wire == Wire::AnthropicMessages {
                for thinking in [
                    json!({"type":"enabled","budget_tokens":1024}),
                    json!({"type":"enabled","budget_tokens":8192}),
                    json!({"type":"adaptive","budget_tokens":1024}),
                    json!({"type":"unknown"}),
                    json!(null),
                ] {
                    let mut unsafe_body = body.clone();
                    unsafe_body["thinking"] = thinking;
                    let result = prepare(
                        &cfg,
                        &frame,
                        &serde_json::to_vec(&unsafe_body).unwrap(),
                        vec![],
                        1,
                    );
                    assert_eq!(result.err().unwrap().name(), "UnsafeWarmThinking");
                }
            }
        }
    }

    /// Empty, capped text, or a tool call whose arguments end mid-JSON. The
    /// latter is deliberately not a usable assistant result on any wire.
    fn stream(wire: Wire, kind: usize, command: &str) -> String {
        let output = u64::from(kind != 0);
        let usage = json!({"prompt_tokens":100,"completion_tokens":output,
            "prompt_tokens_details":{"cached_tokens":90}});
        match wire {
            Wire::ChatCompletions => {
                let delta = match kind {
                    0 => json!({"content":""}),
                    1 => json!({"content":"x"}),
                    _ => json!({"tool_calls":[{"index":0,"id":"call-warm","type":"function",
                        "function":{"name":"shell","arguments":format!("{{\"command\":{command:?}")}}]}),
                };
                let reason = if kind == 0 { "stop" } else { "length" };
                events(&[
                    json!({"choices":[{"index":0,"delta":delta,"finish_reason":reason}]}),
                    json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}],"usage":usage}),
                ]) + "data: [DONE]\n\n"
            }
            Wire::OpenaiResponses => {
                let mut values = vec![json!({"type":"response.created","response":{"id":"r"}})];
                if kind != 0 {
                    let item = if kind == 2 {
                        json!({"type":"function_call","id":"item-warm","call_id":"call-warm",
                            "name":"shell","arguments":format!("{{\"command\":{command:?}"),"status":"incomplete"})
                    } else {
                        json!({"type":"message","id":"item-warm","role":"assistant",
                            "status":"incomplete","content":[{"type":"output_text","text":"x"}]})
                    };
                    values.push(
                        json!({"type":"response.output_item.added","output_index":0,"item":item}),
                    );
                    values.push(
                        json!({"type":"response.output_item.done","output_index":0,"item":item}),
                    );
                }
                let (name, status) = if kind == 0 {
                    ("response.completed", "completed")
                } else {
                    ("response.incomplete", "incomplete")
                };
                values.push(json!({"type":name,"response":{"id":"r","status":status,"output":[],"usage":usage}}));
                events(&values)
            }
            Wire::AnthropicMessages => {
                let mut values = vec![json!({"type":"message_start","message":{"id":"m",
                    "usage":{"input_tokens":10,"cache_read_input_tokens":90,
                    "cache_creation_input_tokens":0,"output_tokens":0}}})];
                if kind != 0 {
                    let block = if kind == 2 {
                        json!({"type":"tool_use","id":"call-warm","name":"shell","input":{}})
                    } else {
                        json!({"type":"text","text":"x"})
                    };
                    values.push(
                        json!({"type":"content_block_start","index":0,"content_block":block}),
                    );
                    if kind == 2 {
                        values.push(json!({"type":"content_block_delta","index":0,
                            "delta":{"type":"input_json_delta","partial_json":format!("{{\"command\":{command:?}")}}));
                    }
                    values.push(json!({"type":"content_block_stop","index":0}));
                }
                let reason = if kind == 0 { "end_turn" } else { "max_tokens" };
                values.push(json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":output}}));
                values.push(json!({"type":"message_stop"}));
                events(&values)
            }
        }
    }

    fn metered<D: Decode + Default>(
        stream: &str,
        width: usize,
    ) -> (Result<()>, Option<lh_core::usage::Usage>) {
        let mut decoder = D::default();
        let input = BufReader::with_capacity(width, stream.as_bytes());
        let result = wire::account(&mut decoder, input);
        assert_eq!(decoder.shown(), ("", ""));
        (result, decoder.usage().unwrap())
    }

    fn strict<D: Decode + Default>(stream: &str) -> Result<lh_core::wire::ModelResult> {
        let mut decoder = D::default();
        wire::decode(
            &mut decoder,
            std::io::BufReader::with_capacity(7, stream.as_bytes()),
            &mut |_| Ok(()),
        )?;
        decoder.result()
    }

    #[test]
    fn all_wires_meter_caps_empty_answers_and_truncated_tools_without_accepting_them() {
        for wire in Wire::ALL {
            for kind in 0..3 {
                let stream = stream(wire, kind, "must-not-run");
                for width in [1, 2, 7, 64, stream.len()] {
                    let (result, usage) = match wire {
                        Wire::ChatCompletions => metered::<chat::Decoder>(&stream, width),
                        Wire::OpenaiResponses => metered::<responses::Decoder>(&stream, width),
                        Wire::AnthropicMessages => metered::<anthropic::Decoder>(&stream, width),
                    };
                    result.unwrap();
                    let usage = usage.unwrap();
                    assert_eq!(usage.prompt_tokens, 100);
                    assert_eq!(usage.completion_tokens, u64::from(kind != 0));
                    assert_eq!(usage.cached_tokens, Some(90));
                }
                let ordinary = match wire {
                    Wire::ChatCompletions => strict::<chat::Decoder>(&stream),
                    Wire::OpenaiResponses => strict::<responses::Decoder>(&stream),
                    Wire::AnthropicMessages => strict::<anthropic::Decoder>(&stream),
                };
                assert_eq!(
                    ordinary.unwrap_err().name(),
                    if kind == 0 {
                        "EmptyResponse"
                    } else {
                        "IncompleteResponse"
                    }
                );
            }
        }
    }

    #[test]
    fn one_exchange_preserves_identity_meters_discarded_output_and_never_runs_tools() {
        for wire in Wire::ALL {
            for kind in 0..3 {
                let dir = tempdir();
                let marker = dir.path().join("tool-must-not-run");
                let command = format!("touch {}", marker.display());
                let peer = Peer::start(vec![lh_testkit::response(&stream(wire, kind, &command))]);
                let (_cfg_dir, cfg, frame, body) = fixture(wire, &peer.url);
                let snapshot = prepared(&cfg, &frame, &body);
                let client = Client::new(None, false, Clock::test(None)).unwrap();
                let (warm, confirmed) =
                    execute(&snapshot, Phase::Streaming, &client, &Flag::new(false));
                assert!(confirmed);
                assert!(warm.valid());
                assert_eq!(warm.at_ms, TEST_START_MS);
                assert_eq!(warm.source, 77);
                assert_eq!(warm.exchange.attempt, 1);
                assert_eq!(warm.exchange.retry_ms, None);
                assert_eq!(warm.exchange.error, None);
                assert_eq!(warm.exchange.usage.unwrap().prompt_tokens, 100);
                assert!(warm.exchange.cost_usd_estimate.is_some());
                assert!(!marker.exists());
                let requests = peer.finish();
                assert_eq!(requests.len(), 1);
                assert_eq!(requests[0].body.as_slice(), snapshot.body.as_ref());
                assert!(
                    requests[0]
                        .head
                        .contains("authorization: Bearer synthetic-secret\r\n")
                );
                assert!(
                    requests[0]
                        .head
                        .contains("session-id: synthetic-session-cache\r\n")
                );
                assert!(
                    !requests[0]
                        .head
                        .to_ascii_lowercase()
                        .contains("x-codex-turn-state")
                );
                let diagnostic = serde_json::to_string(&warm).unwrap();
                for secret in [
                    "synthetic-secret",
                    "frozen user input",
                    "synthetic-turn-private",
                ] {
                    assert!(!diagnostic.contains(secret));
                }
            }
        }
    }

    #[test]
    fn failures_never_retry_renew_auth_or_confirm_a_refresh() {
        for status in [401, 429, 503] {
            let peer = Peer::start(vec![format!(
                "HTTP/1.1 {status} Failed\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ).into_bytes()]);
            let (dir, mut cfg, frame, body) = fixture(Wire::ChatCompletions, &peer.url);
            let marker = dir.path().join("auth-must-not-run");
            cfg.profile.api_key_command = Some(format!("touch {}", marker.display()));
            let snapshot = prepared(&cfg, &frame, &body);
            let client = Client::new(None, false, Clock::test(None)).unwrap();
            let (warm, confirmed) = execute(&snapshot, Phase::Idle, &client, &Flag::new(false));
            assert!(!confirmed);
            assert!(warm.valid());
            assert_eq!(warm.exchange.http_status, status);
            assert_eq!(warm.exchange.error.as_deref(), Some("HttpStatus"));
            assert_eq!(warm.exchange.retry_ms, None);
            assert_eq!(warm.exchange.usage, None);
            assert!(!marker.exists());
            assert_eq!(peer.finish().len(), 1);
        }
    }

    #[test]
    fn missing_usage_never_confirms_and_cancellation_sends_nothing() {
        let peer = Peer::start(vec![lh_testkit::response(
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        )]);
        let (_dir, cfg, frame, body) = fixture(Wire::ChatCompletions, &peer.url);
        let snapshot = prepared(&cfg, &frame, &body);
        let client = Client::new(None, false, Clock::test(None)).unwrap();
        let (warm, confirmed) = execute(&snapshot, Phase::Idle, &client, &Flag::new(false));
        assert!(!confirmed);
        assert_eq!(warm.exchange.usage, None);
        assert!(warm.valid());
        assert_eq!(peer.finish().len(), 1);
        let (warm, confirmed) = execute(&snapshot, Phase::Idle, &client, &Flag::new(true));
        assert!(!confirmed);
        assert_eq!(warm.exchange.http_status, 0);
        assert_eq!(warm.exchange.error.as_deref(), Some("Cancelled"));
        assert!(warm.valid());
    }

    #[test]
    fn a_protocol_terminator_does_not_hide_a_truncated_http_body() {
        for wire in Wire::ALL {
            let stream = stream(wire, 1, "must-not-run");
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",
                stream.len() + 1,
            );
            let peer = Peer::start(vec![response.into_bytes()]);
            let (_dir, cfg, frame, body) = fixture(wire, &peer.url);
            let snapshot = prepared(&cfg, &frame, &body);
            let client = Client::new(None, false, Clock::test(None)).unwrap();
            let (warm, confirmed) = execute(&snapshot, Phase::Idle, &client, &Flag::new(false));
            assert!(!confirmed);
            assert!(warm.valid());
            assert_eq!(warm.exchange.usage.unwrap().prompt_tokens, 100);
            assert_eq!(warm.exchange.error.as_deref(), Some("TransportFailed"));
            assert_eq!(peer.finish().len(), 1);
        }
    }

    #[test]
    fn terminal_markers_and_transport_framing_are_required_even_with_usage() {
        for wire in Wire::ALL {
            let complete = stream(wire, 1, "must-not-run");
            let last = complete.trim_end().rfind("data: ").unwrap();
            for broken in [
                complete[..last].to_owned(),
                complete.clone() + "not whitespace",
            ] {
                let peer = Peer::start(vec![lh_testkit::response(&broken)]);
                let (_dir, cfg, frame, body) = fixture(wire, &peer.url);
                let snapshot = prepared(&cfg, &frame, &body);
                let client = Client::new(None, false, Clock::test(None)).unwrap();
                let (warm, confirmed) = execute(&snapshot, Phase::Idle, &client, &Flag::new(false));
                assert!(!confirmed);
                assert!(warm.exchange.error.is_some());
                assert!(warm.valid());
                if wire != Wire::OpenaiResponses || broken.ends_with("not whitespace") {
                    assert_eq!(warm.exchange.usage.unwrap().prompt_tokens, 100);
                }
                assert_eq!(peer.finish().len(), 1);
            }
        }
    }
}
