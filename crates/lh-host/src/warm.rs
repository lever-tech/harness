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
    io::BufReader,
    time::{Duration, Instant},
};

/// A one-token reply needs little output, but encrypted reasoning and terminal
/// accounting still have room. Each SSE event has its wire's separate bound.
const STREAM_LIMIT: usize = 16 * 1024 * 1024;
/// The one bound on a refresh, from its start: nothing else cancels it for
/// taking long.
pub const TOTAL_TIMEOUT: Duration = Duration::from_secs(30);

/// What one refresh sends, where, and what prices its billing.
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

/// Sends `refresh` once. The bool confirms a fully framed terminal
/// accounting drain, not the validity of its answer. `None` when it never
/// reached the provider and reported no usage: there is nothing to bill.
pub fn send(refresh: &Refresh, phase: Phase, client: &Client, flag: &Flag) -> Option<(Warm, bool)> {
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
    if exchange.http_status == 0 && exchange.usage.is_none() {
        return None;
    }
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
    Some((warm, confirmed))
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
