//! One cache refresh: exactly one HTTP exchange, with no retries, credential
//! commands, generated messages, provider-state replay or tool execution.
//! Its output is drained only for accounting.
use crate::{
    cancel::{self, Flag},
    http::{Client, Request},
};
use lh_core::{
    error::{Error, Fact, Result},
    record::{Attempt, Failure, Warm},
    usage::Cost,
    warming::Phase,
    wire::{self, CacheTtl, Decode, Wire, anthropic, chat, responses},
};
use std::{
    io::{BufReader, Read},
    time::{Duration, Instant},
};

/// A one-token reply needs little output, but encrypted reasoning and terminal
/// accounting still have room. Each SSE event has its wire's separate bound.
const STREAM_LIMIT: usize = 16 * 1024 * 1024;
/// The one bound on a refresh, from its start: nothing else cancels it for
/// taking long.
pub const TOTAL_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Refresh<'a> {
    pub endpoint: &'a str,
    pub wire: Wire,
    pub body: &'a [u8],
    /// Attached at send time, with the current key.
    pub headers: &'a [(String, String)],
    pub cost: Option<Cost>,
    pub cache_ttl: Option<CacheTtl>,
    /// The body's fingerprint, as its billing record names it.
    pub sha256: &'a str,
    /// Where the log ended when the real request it repeats was sent.
    pub source: u64,
}

/// Billing and failure evidence are independent: a failed connect has no usage.
pub struct Outcome {
    pub billing: Option<(Warm, bool)>,
    pub error: Option<Error>,
}

/// Sends `refresh` once. The bool confirms a fully framed terminal
/// accounting drain, not the validity of its answer. `None` when it never
/// reached the provider and reported no usage: there is nothing to bill.
pub fn send(refresh: &Refresh, phase: Phase, client: &Client, flag: &Flag) -> Outcome {
    let clock = client.clock();
    let started = clock.now();
    let deadline = started + TOTAL_TIMEOUT;
    let mut warm = Warm {
        at_ms: clock.wall_ms(),
        phase,
        source: refresh.source,
        exchange: Attempt {
            attempt: 1,
            body_sha256: refresh.sha256.into(),
            ..Attempt::default()
        },
    };
    let exchange = &mut warm.exchange;
    let result = match refresh.wire {
        Wire::ChatCompletions => {
            exchange_with::<chat::Decoder>(refresh, client, flag, deadline, exchange)
        }
        Wire::OpenaiResponses => {
            exchange_with::<responses::Decoder>(refresh, client, flag, deadline, exchange)
        }
        Wire::AnthropicMessages => {
            exchange_with::<anthropic::Decoder>(refresh, client, flag, deadline, exchange)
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
    exchange.ms = (clock.since(started).as_millis())
        .try_into()
        .unwrap_or(u64::MAX);
    exchange.cost_usd_estimate = (exchange.usage)
        .filter(|usage| !usage.reports_cost())
        .zip(refresh.cost)
        .and_then(|(usage, cost)| usage.estimate(&cost, refresh.cache_ttl));
    let failure = result
        .err()
        .filter(|error| error.name() != Error::CANCELLED);
    let billing =
        (exchange.http_status != 0 || exchange.usage.is_some()).then_some((warm, confirmed));
    Outcome {
        billing,
        error: failure,
    }
}

fn exchange_with<D: Decode + Default>(
    refresh: &Refresh,
    client: &Client,
    flag: &Flag,
    deadline: Instant,
    exchange: &mut Attempt,
) -> Result<()> {
    let request = Request {
        body: refresh.body,
        headers: refresh.headers,
        timeout_ms: lh_config::settings::IDLE_TIMEOUT_S * 1000,
        deadline: Some(deadline),
        response_limit: STREAM_LIMIT,
        ..Request::default()
    };
    let mut decoder = D::default();
    let result = client
        .post(refresh.endpoint, request, flag)
        .and_then(|mut response| {
            exchange.http_status = response.status;
            let result = match response.status {
                200 if response.event_stream => {
                    wire::account(&mut decoder, BufReader::new(&mut response))
                }
                200 => Err(Error::new("NotEventStream")),
                status => {
                    let mut bytes = Vec::new();
                    let read = (&mut response).take(8192).read_to_end(&mut bytes);
                    let value = read.ok().and_then(|_| lh_core::json::value(&bytes).ok());
                    let provider = value
                        .as_ref()
                        .map(lh_core::diagnostic::Provider::parse)
                        .unwrap_or_default();
                    Err(Error::new("HttpStatus")
                        .with(Fact::Status(status))
                        .with(Fact::Provider(provider)))
                }
            };
            exchange.bytes = response.bytes;
            result.map_err(|error| {
                let mut provider = decoder
                    .provider()
                    .cloned()
                    .or_else(|| {
                        error.facts().iter().find_map(|fact| match fact {
                            Fact::Provider(provider) => Some(provider.clone()),
                            _ => None,
                        })
                    })
                    .unwrap_or_default();
                provider.status = response.status;
                provider.request_id = response.request_id.clone().or(provider.request_id);
                // Headers were built by the host; only their credential values are secrets.
                let secrets: Vec<_> = refresh
                    .headers
                    .iter()
                    .filter_map(|(name, value)| {
                        if name.eq_ignore_ascii_case("authorization") {
                            Some(value.strip_prefix("Bearer ").unwrap_or(value))
                        } else if name.eq_ignore_ascii_case("x-api-key") {
                            Some(value.as_str())
                        } else {
                            None
                        }
                    })
                    .collect();
                // Do not retain the unredacted temporary provider fact.
                let mut sanitized = Error::new(error.name());
                for fact in error
                    .facts()
                    .iter()
                    .filter(|fact| !matches!(fact, Fact::Provider(_)))
                {
                    sanitized = sanitized.with(fact.clone());
                }
                sanitized.with(Fact::Provider(provider.sanitized(&secrets)))
            })
        });
    // A partial stream may have trustworthy input accounting. Record it even
    // on failure, but never turn it into a confirmed refresh or a retry.
    let usage = decoder.usage();
    exchange.usage = usage.as_ref().ok().copied().flatten();
    result.and(usage.map(|_| ()))
}
