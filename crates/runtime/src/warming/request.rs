//! This module holds the replay material for one real request: its refresh body,
//! with only the output cap changed, and where and how it goes. It never holds a
//! credential, because the driver attaches the current key when it sends.
use lh_core::error::{Error, Result};
use lh_core::{
    record::Frame,
    usage::Cost,
    warming::Phase,
    wire::{CacheTtl, Wire},
};
use lh_engine::warming::Snapshot;
use lh_host::{cancel::Flag, config::Config, http::Client, warm};
use std::sync::Arc;

pub(crate) struct Prepared {
    pub(crate) snapshot: Snapshot,
    body: Arc<[u8]>,
    endpoint: Arc<str>,
    backend: Option<String>,
    wire: Wire,
    cache_ttl: Option<CacheTtl>,
    /// This is the session's prompt-cache key, which backends route by.
    session: Arc<str>,
    pub(super) sha256: String,
}

pub(crate) fn prepare(
    cfg: &Config,
    frame: &Frame,
    warm: &Arc<[u8]>,
    session: &str,
    source: u64,
) -> Result<Prepared> {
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
    // A known cheap price is still a snapshot, so only the lane decides economics.
    let explicit_writes = frame.wire == Wire::AnthropicMessages
        || frame
            .extra_body
            .as_ref()
            .and_then(|extra| extra.get("cache_control"))
            .is_some_and(|cache| cache["type"].as_str() == Some("ephemeral"));
    let cost = cfg
        .profile
        .rates(&frame.model)
        .filter(|cost| priced(*cost, explicit_writes))
        .ok_or_else(|| Error::new("WarmPriceUnavailable"))?;
    let digest = lh_host::file::sha256(warm);
    Ok(Prepared {
        snapshot: Snapshot {
            ttl_s,
            cost,
            explicit_writes,
            source,
        },
        body: warm.clone(),
        endpoint: frame.endpoint.as_str().into(),
        backend: lh_core::wire::request::backend_host(&frame.endpoint),
        wire: frame.wire,
        cache_ttl: frame.cache_ttl,
        session: session.into(),
        sha256: lh_core::digest::hex(&digest[..8]),
    })
}

/// Prompt size is not known yet, so any complete pricing tier qualifies, including zero rates; the
/// lane selects the tier once ordinary usage arrives.
fn priced(cost: Cost, explicit_writes: bool) -> bool {
    let known = |rates: Cost| {
        rates.cache_read_usd_per_million.is_some()
            && (!explicit_writes || rates.cache_write_usd_per_million.is_some())
    };
    cost.valid() && (known(cost.rates(0)) || known(cost.rates(u64::MAX)))
}

impl Prepared {
    /// Sends the refresh once with `key` and the backend's headers, but never the real turn's
    /// routing token.
    pub(crate) fn send(
        &self,
        key: Option<&str>,
        phase: Phase,
        client: &Client,
        flag: &Flag,
    ) -> warm::Outcome {
        let backend = self.backend.as_deref();
        let headers = crate::execution::headers(self.wire, backend, key, &self.session, None);
        let refresh = warm::Refresh {
            endpoint: &self.endpoint,
            wire: self.wire,
            body: &self.body,
            headers: &headers,
            cost: Some(self.snapshot.cost),
            cache_ttl: self.cache_ttl,
            sha256: &self.sha256,
            source: self.snapshot.source,
        };
        warm::send(&refresh, phase, client, flag)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::conversation::{Message, Role};
    use lh_core::error::Result;
    use lh_core::json;
    use lh_core::media::Urls;
    use lh_core::wire::{self, Decode, anthropic, chat, responses};
    use lh_core::wire::{Effort, Target};
    use lh_host::clock::{Clock, TEST_START_MS};
    use lh_host::http::Client;
    use lh_testkit::{Peer, TempDir, config, events, tempdir, write};
    use serde_json::Value;
    use serde_json::json;
    use std::io::BufReader;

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
        let cfg = crate::test_support::loaded(&path, None);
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
        let target = Target {
            endpoint,
            model: "m",
            max_tokens: frame.max_tokens,
            effort: frame.effort,
            cache_key: "synthetic-session-cache",
            cache_ttl: CacheTtl::FiveMinutes,
            ..Target::default()
        };
        let messages = [
            Message::text(Role::System, frame.instructions.clone()),
            Message::text(Role::User, "frozen user input".into()),
        ];
        let (tools, urls) = (frame.tools.clone(), &mut Urls::default());
        let request = wire.request(&target, tools, &messages, urls, lh_host::file::sha256);
        let mut body = request.unwrap().body;
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        (dir, cfg, frame, body)
    }

    fn prepared(cfg: &Config, frame: &Frame, body: &Value) -> Prepared {
        let warm = wire::warm_body(frame.wire, &mut body.clone()).unwrap();
        prepare(cfg, frame, &Arc::from(warm), "synthetic-session-cache", 77).unwrap()
    }

    fn send(
        snapshot: &Prepared,
        phase: Phase,
        cancelled: bool,
    ) -> Option<(lh_core::record::Warm, bool)> {
        let client = Client::new(None, false, Clock::test(None)).unwrap();
        snapshot
            .send(
                Some("synthetic-secret"),
                phase,
                &client,
                &Flag::new(cancelled),
            )
            .billing
    }
    fn served(wire: Wire, reply: Vec<u8>) -> (Peer, TempDir, Prepared) {
        let peer = Peer::start(vec![reply]);
        let (dir, cfg, frame, body) = fixture(wire, &peer.url);
        let snapshot = prepared(&cfg, &frame, &body);
        (peer, dir, snapshot)
    }
    fn refusal(cfg: &Config, frame: &Frame, warm: &Arc<[u8]>, source: u64) -> &'static str {
        prepare(cfg, frame, warm, "s", source).err().unwrap().name()
    }

    #[test]
    fn the_final_payload_changes_only_its_cap_and_holds_no_credential() {
        for wire in Wire::ALL {
            let (_dir, mut cfg, frame, mut body) = fixture(wire, "http://127.0.0.1:1");
            let snapshot = prepared(&cfg, &frame, &body);
            let responses = wire == Wire::OpenaiResponses;
            let cap = if responses {
                "max_output_tokens"
            } else {
                "max_tokens"
            };
            body[cap] = 1.into();
            assert_eq!(json::value(&snapshot.body).unwrap(), body);
            let facts = &snapshot.snapshot;
            assert_eq!((facts.ttl_s, facts.source), (300, 77));
            assert_eq!(Some(facts.cost), cfg.profile.cost);
            assert_eq!(facts.explicit_writes, wire == Wire::AnthropicMessages);
            // The replay material never holds a credential: the key comes with each send.
            assert!(!String::from_utf8_lossy(&snapshot.body).contains("synthetic-secret"));
            cfg.profile.model = "another-model".into();
            let warm = Arc::from(&b"{}"[..]);
            assert_eq!(refusal(&cfg, &frame, &warm, 77), "WarmFrameMismatch");
        }
    }

    #[test]
    fn an_overridden_model_cannot_warm_at_another_models_configured_prices() {
        let endpoint = "https://api.anthropic.com/v1/messages";
        let (_dir, mut cfg, mut frame, _body) = fixture(Wire::AnthropicMessages, endpoint);
        cfg.profile.prompt_cache = None;
        let warm: Arc<[u8]> = Arc::from(&b"{}"[..]);
        assert!(prepare(&cfg, &frame, &warm, "s", 77).is_ok());
        cfg.profile.model = "different-model".into();
        frame.model = "different-model".into();
        assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(300));
        assert!(cfg.profile.cost.is_some());
        assert_eq!(refusal(&cfg, &frame, &warm, 77), "WarmPriceUnavailable");
        frame.model = "m".into();
        assert_eq!(refusal(&cfg, &frame, &warm, 77), "WarmFrameMismatch");
        frame.model = "different-model".into();
        frame.endpoint = "https://gateway.invalid/messages".into();
        cfg.profile.endpoint.clone_from(&frame.endpoint);
        assert_eq!(refusal(&cfg, &frame, &warm, 77), "WarmCacheLifetimeUnknown");
    }

    #[test]
    fn unknown_or_invalid_metadata_skips_and_known_cheap_prices_remain() {
        let junk: Arc<[u8]> = Arc::from(&b"not JSON"[..]);
        for wire in Wire::ALL {
            let (_dir, cfg, frame, body) = fixture(wire, "http://127.0.0.1:1");
            let mut unknown = cfg.clone();
            unknown.profile.prompt_cache = None;
            assert_eq!(
                refusal(&unknown, &frame, &junk, 1),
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
                assert_eq!(refusal(&unknown, &frame, &junk, 1), "WarmPriceUnavailable");
            }
            let mut cheap = cfg.clone();
            cheap.profile.cost = Some(Cost {
                input_usd_per_million: 0.0,
                output_usd_per_million: 0.0,
                cache_read_usd_per_million: Some(0.0),
                cache_write_usd_per_million: Some(0.0),
                above: None,
            });
            let cost = prepared(&cheap, &frame, &body).snapshot.cost;
            assert_eq!(Some(cost), cheap.profile.cost);
        }
    }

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
                    for kind in ["added", "done"] {
                        let kind = format!("response.output_item.{kind}");
                        values.push(json!({"type":kind,"output_index":0,"item":item}));
                    }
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
                    let start =
                        json!({"type":"content_block_start","index":0,"content_block":block});
                    values.push(start);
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
        let input = BufReader::with_capacity(7, stream.as_bytes());
        wire::decode(&mut decoder, input, &mut |_, _| Ok(()))?;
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
                let refused = if kind == 0 {
                    "EmptyResponse"
                } else {
                    "IncompleteResponse"
                };
                assert_eq!(ordinary.unwrap_err().name(), refused);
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
                let reply = lh_testkit::response(&stream(wire, kind, &command));
                let (peer, _cfg_dir, snapshot) = served(wire, reply);
                let (warm, confirmed) = send(&snapshot, Phase::Streaming, false).unwrap();
                assert!(confirmed && warm.valid());
                assert_eq!((warm.at_ms, warm.source), (TEST_START_MS, 77));
                let exchange = &warm.exchange;
                assert_eq!((exchange.attempt, exchange.retry_ms), (1, None));
                assert_eq!(warm.exchange.error, None);
                assert_eq!(warm.exchange.usage.unwrap().prompt_tokens, 100);
                assert!(warm.exchange.cost_usd_estimate.is_some());
                assert!(!marker.exists());
                let requests = peer.finish();
                assert_eq!(requests.len(), 1);
                assert_eq!(requests[0].body.as_slice(), snapshot.body.as_ref());
                let key = match wire {
                    Wire::AnthropicMessages => "x-api-key: synthetic-secret\r\n",
                    _ => "authorization: Bearer synthetic-secret\r\n",
                };
                assert!(requests[0].head.contains(key), "the key comes at send time");
                let head = requests[0].head.to_ascii_lowercase();
                assert!(!head.contains("x-codex-turn-state"));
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
    fn failed_refreshes_keep_sanitized_provider_evidence_without_payloads() {
        for wire in Wire::ALL {
            let body = json!({"error":{"type":"overloaded_error","code":"busy",
                "message":"synthetic-secret try later", "payload":"private-input"}})
            .to_string();
            let reply = format!("HTTP/1.1 503 Failed\r\nContent-Type: application/json\r\nX-Request-Id: req-warm\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes();
            let (peer, _dir, snapshot) = served(wire, reply);
            let client = Client::new(None, false, Clock::test(None)).unwrap();
            let warm::Outcome { billing, error } = snapshot.send(
                Some("synthetic-secret"),
                Phase::Streaming,
                &client,
                &Flag::new(false),
            );
            assert!(billing.is_some());
            let diagnostic = lh_core::diagnostic::Diagnostic::of(&error.unwrap(), TEST_START_MS);
            let provider = diagnostic.provider.as_ref().unwrap();
            assert_eq!(provider.status, 503);
            assert_eq!(provider.error_type.as_deref(), Some("overloaded_error"));
            assert_eq!(provider.code.as_deref(), Some("busy"));
            assert_eq!(provider.request_id.as_deref(), Some("req-warm"));
            assert_eq!(provider.message.as_deref(), Some("[redacted] try later"));
            let encoded = serde_json::to_string(&diagnostic).unwrap();
            assert!(!encoded.contains("synthetic-secret"));
            assert!(!encoded.contains("private-input"));
            assert_eq!(peer.finish().len(), 1);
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
            let (warm, confirmed) = send(&snapshot, Phase::Idle, false).unwrap();
            assert!(!confirmed && warm.valid());
            let exchange = &warm.exchange;
            assert_eq!(
                (exchange.http_status, exchange.error.as_deref()),
                (status, Some("HttpStatus"))
            );
            assert_eq!((exchange.retry_ms, &exchange.usage), (None, &None));
            assert!(!marker.exists());
            assert_eq!(peer.finish().len(), 1);
        }
    }

    #[test]
    fn missing_usage_never_confirms_and_cancellation_sends_nothing() {
        let (peer, _dir, snapshot) = served(
            Wire::ChatCompletions,
            lh_testkit::response(
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            ),
        );
        let (warm, confirmed) = send(&snapshot, Phase::Idle, false).unwrap();
        assert!(!confirmed && warm.valid());
        assert_eq!(warm.exchange.usage, None);
        assert_eq!(peer.finish().len(), 1);
        // The refresh was cancelled before it connected, so nothing reached the
        // provider and there is nothing to bill.
        assert!(send(&snapshot, Phase::Idle, true).is_none());
    }

    #[test]
    fn a_protocol_terminator_does_not_hide_a_truncated_http_body() {
        for wire in Wire::ALL {
            let stream = stream(wire, 1, "must-not-run");
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",
                stream.len() + 1,
            );
            let (peer, _dir, snapshot) = served(wire, response.into_bytes());
            let (warm, confirmed) = send(&snapshot, Phase::Idle, false).unwrap();
            assert!(!confirmed && warm.valid());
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
                let (peer, _dir, snapshot) = served(wire, lh_testkit::response(&broken));
                let (warm, confirmed) = send(&snapshot, Phase::Idle, false).unwrap();
                assert!(!confirmed && warm.valid());
                assert!(warm.exchange.error.is_some());
                if wire != Wire::OpenaiResponses || broken.ends_with("not whitespace") {
                    assert_eq!(warm.exchange.usage.unwrap().prompt_tokens, 100);
                }
                assert_eq!(peer.finish().len(), 1);
            }
        }
    }
}
