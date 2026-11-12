//! The model call: the request body, its attempts, retry and renewal, and
//! what a broken stream keeps.
use crate::{
    Engine, Run,
    host::{Boundary, Host, Renewal},
};
use lh_core::{
    conversation::{Message, Role},
    error::{Error, Fact, Result},
    event::Event,
    record::{Attempt, Failure, Frame, Record},
    usage::Speed,
    warming::Mode,
    wire::{ModelResult, Wire},
};
use std::time::Duration;

/// Backoff doubles from this base; jitter stays below the ceiling.
/// Retry-After may exceed the ceiling when the elapsed budget permits.
pub const RETRY_BASE: Duration = Duration::from_millis(500);
pub const RETRY_CEILING: Duration = Duration::from_secs(60);
pub const MAX_ATTEMPTS: u32 = 64;

#[allow(clippy::pub_use)]
pub use lh_core::wire::request::{Body, body, cache_key, reasoning, backend_host};

/// One attempt as the engine asks for it. Credentials never cross: the host
/// attaches its current key and the backend's headers.
pub struct ModelRequest<'a> {
    pub endpoint: &'a str,
    pub wire: Wire,
    pub body: &'a Body,
    /// The run's routing token, which the host sends where it belongs.
    pub affinity: Option<&'a str>,
    /// The session's prompt-cache key, for the backends that route by it.
    pub cache_key: &'a str,
}

#[allow(clippy::pub_use)]
pub use lh_core::wire::stream::Exchange;

impl Engine {
    /// One model call within an elapsed retry budget and a finite attempt bound.
    /// A single credential renewal after a 401 shares those bounds. After a broken stream the text so far is
    /// recorded as an assistant message, so the next attempt continues from
    /// what the user saw; otherwise every attempt sends the same body. Claude
    /// takes no reply to continue, so there a retry drops that text. A failure
    /// of the request itself marks the run's `request_failed`.
    pub fn call(&self, host: &mut dyn Host, run: &mut Run) -> Result<ModelResult> {
        self.call_context(host, run, None)
    }

    /// Summary input is transient: it is never installed as active context,
    /// and a broken summary stream never writes an assistant prefix.
    pub(crate) fn call_context(
        &self,
        host: &mut dyn Host,
        run: &mut Run,
        context: Option<&[Message]>,
    ) -> Result<ModelResult> {
        host.credential(false)?;
        let mut frame = frame(host).clone();
        if context.is_some()
            && let Some(model) = &self.settings.profile.compaction.summary_model
        {
            frame.model.clone_from(model);
        }
        let mut body = self
            .request(host, &frame, context)
            .inspect_err(|_| run.request_failed = true)?;
        let (mut attempt, mut renewed) = (0, false);
        let began = host.now();
        let budget_ms = u64::from(self.settings.file.retry_budget_s) * 1000;
        let limit = attempt_limit(self.settings.file.retry_budget_s);
        loop {
            run.boundary(host, Boundary::Step)?;
            host.observe(Event::Requested)?;
            let started = host.now();
            let exchange = crate::stream::attempt(
                host,
                ModelRequest {
                    endpoint: &frame.endpoint,
                    wire: frame.wire,
                    body: &body,
                    affinity: run.affinity.as_deref(),
                    cache_key: &self.cache_key,
                },
            );
            // A response head may supply routing state even when its body
            // failed. Every later attempt sees the first value.
            if run.affinity.is_none() {
                run.affinity = exchange.affinity;
            }
            let Exchange {
                result,
                usage,
                content,
                reasoning,
                status,
                retry_after,
                bytes,
                output_ms,
                answer_ms,
                ..
            } = exchange;
            // Framing-valid accounting is independent of semantic reply
            // failure, transcript rejection or late cancellation: it was spent.
            // A reply that reuses an earlier call ID cannot be answered.
            let transcript = &host.history().transcript;
            let result = result.and_then(|r| {
                if context.is_some() {
                    Ok(r)
                } else {
                    transcript.check(&r.message).map(|()| r)
                }
            });
            let result = run.boundary(host, Boundary::Step).and(result);
            // A short-lived key may have expired since the run began.
            let renew =
                status == 401 && !renewed && self.settings.profile.api_key_command.is_some();
            let renew = renew && budget_ms > 0;
            let wait = retry_after.unwrap_or_default();
            let retryable = result.as_ref().is_err_and(|error| retryable(error, status));
            let remaining = budget_ms.saturating_sub(host.now().since(began));
            let delay = if (renew || retryable) && attempt + 1 < limit && remaining > 0 {
                let seed = (self.digest)(
                    format!("{}:{attempt}:{}", self.cache_key, body.sha256).as_bytes(),
                );
                let seed = u64::from_le_bytes(seed[..8].try_into().expect("eight digest bytes"));
                let delay = if renew {
                    Duration::ZERO
                } else {
                    jittered(attempt, seed).max(wait)
                };
                (delay.as_millis() < u128::from(remaining)).then_some(delay)
            } else {
                None
            };
            let result = result.map_err(|error| host.diagnose(error));
            let Failure { error, detail, at } = Failure::of(&result);
            let timings = (result.as_ref().ok())
                .map(|r| r.speed)
                .filter(|s| *s != Speed::default());
            // The profile's price for the model the request went to, when
            // the provider sends none, or sends a zero against real tokens.
            let estimate = (usage.filter(|u| !u.reports_cost()))
                .zip(self.settings.profile.rates(&frame.model))
                .and_then(|(usage, cost)| usage.estimate(&cost, frame.cache_ttl));
            let ms = host.now().since(started);
            log(
                host,
                Record::Attempt(Attempt {
                    summary: context.is_some(),
                    attempt: attempt + 1,
                    http_status: status,
                    error,
                    detail,
                    at,
                    bytes,
                    ms,
                    retry_ms: delay.map(|d| d.as_millis() as u64),
                    output_ms,
                    answer_ms,
                    usage,
                    cost_usd_estimate: estimate,
                    timings,
                    body_sha256: body.sha256.clone(),
                    unsent_thinking: body.unsent,
                }),
            )?;
            let error = match result {
                Ok(mut result) => {
                    // Where the reply came from and what came before it, so
                    // its state goes back only while that holds.
                    if let Some(state) = &mut result.message.provider_state {
                        state.endpoint.clone_from(&frame.endpoint);
                        state.model.clone_from(&frame.model);
                        state.prefix.clone_from(&body.prefix);
                    }
                    return Ok(result);
                }
                Err(error) => error,
            };
            // Text still trusted: a fault that left a stream which framed
            // correctly, or a cancellation mid-stream. A semantic finish
            // keeps nothing: it carries no reply. The next attempt then
            // sends the conversation with that text.
            let cancelled = error.name() == Error::CANCELLED;
            // A completed empty answer is retried unchanged, even if it
            // streamed thinking. Only a broken stream or a cancel keeps a
            // prefix.
            let empty = error.name() == Error::EMPTY_RESPONSE;
            let dropped = (empty && (!content.is_empty() || !reasoning.is_empty()))
                || (frame.wire == Wire::AnthropicMessages && !cancelled && !content.is_empty());
            let keep = context.is_none()
                && (retryable || cancelled)
                && !empty
                && record_shown(host, frame.wire, content, reasoning, cancelled)?;
            if keep && delay.is_some() {
                body = self
                    .request(host, &frame, context)
                    .inspect_err(|_| run.request_failed = true)?;
            }
            let Some(delay) = delay else {
                run.request_failed = !cancelled;
                return Err(error);
            };
            if dropped {
                host.observe(Event::Dropped)?;
            }
            let until = host.now().after(delay.as_millis() as u64);
            run.boundary(host, Boundary::Until(until))?;
            if renew {
                renew_credential(host, run).inspect_err(|_| run.request_failed = true)?;
                renewed = true;
            }
            if host.now().since(began) >= budget_ms {
                run.request_failed = true;
                return Err(error);
            }
            attempt += 1;
        }
    }
    /// The request body for the conversation so far, its files read back,
    /// with the shell tool naming the session's shell.
    fn request(
        &self,
        host: &mut dyn Host,
        frame: &Frame,
        context: Option<&[Message]>,
    ) -> Result<Body> {
        let mut urls = host.media(&self.settings.profile.media)?;
        let placed = Frame {
            tools: lh_core::conversation::placed(&frame.tools, host.shell()),
            ..frame.clone()
        };
        let messages = context.unwrap_or(&host.history().messages);
        let warm = self.settings.file.cache_warming != Mode::Off;
        body(
            &placed,
            messages,
            &mut urls,
            &self.cache_key,
            self.digest,
            warm,
        )
    }
}

/// The newest frame, which a started session always has: where requests
/// go, how, and what they carry.
pub(crate) fn frame(host: &dyn Host) -> &Frame {
    (host.history().frame.as_ref()).expect("a session starts with a frame")
}

pub(crate) fn log(host: &mut dyn Host, record: Record) -> Result<()> {
    host.append(record.clone())?;
    host.observe(Event::Record(record))
}

/// Renews the refused credential. An opaque key cannot prove it still names
/// the same auth owner, so any successful renewal drops the run's routing
/// state (RV02); the refused key again fails at once (TRN02).
fn renew_credential(host: &mut dyn Host, run: &mut Run) -> Result<()> {
    let renewal = host.credential(true)?;
    run.affinity = None;
    match renewal {
        Renewal::Renewed => Ok(()),
        Renewal::Same => {
            let error = Error::new("KeyRejected")
                .with(Fact::Status(401))
                .with(Fact::Reason(
                    "the key command printed the refused key again".into(),
                ));
            Err(host.credential_failure(error))
        }
    }
}

/// Record the text a broken stream showed, if any. Its tool calls are never
/// kept, run, or sent back. Claude refuses a request that ends in its own
/// reply, so there the text is kept only when cancelled: the user's next
/// prompt follows it. A retry drops it, and says so.
pub(crate) fn record_shown(
    host: &mut dyn Host,
    wire: Wire,
    content: String,
    reasoning: String,
    cancelled: bool,
) -> Result<bool> {
    if wire == Wire::AnthropicMessages && !cancelled {
        return Ok(false);
    }
    let chat = wire == Wire::ChatCompletions;
    let reasoning = (chat && !reasoning.is_empty()).then_some(reasoning);
    if content.trim().is_empty() && reasoning.is_none() {
        return Ok(false);
    }
    let mut message = Message::text(Role::Assistant, content);
    message.reasoning = reasoning;
    log(
        host,
        Record::Message {
            input: None,
            message,
        },
    )?;
    Ok(true)
}

/// Faults that left no reply and may leave one on a repeat: drops, timeouts,
/// a stream cut before its end, an empty reply, provider errors, retryable
/// HTTP statuses, and tool calls that cannot be answered (no usable or a
/// reused ID, too many). Malformed data, authorization, and a reply the
/// provider ended itself — a cap, a filter, a refusal — are final: the same
/// request gets the same bytes.
pub fn retryable(error: &Error, status: u16) -> bool {
    lh_core::diagnostic::recovery(error, status) == lh_core::diagnostic::Recovery::Transient
}

pub fn attempt_limit(budget_s: u32) -> u32 {
    (u64::from(budget_s) * 1000 / 500 + 1).min(u64::from(MAX_ATTEMPTS)) as u32
}

pub fn jittered(attempt: u32, seed: u64) -> Duration {
    let floor = backoff(attempt).as_millis().min(30_000) as u64;
    Duration::from_millis(floor + seed % floor)
}

/// `base * 2^attempt` for the zero-based attempt, saturating at the ceiling.
pub fn backoff(attempt: u32) -> Duration {
    (RETRY_BASE * (1 << attempt.min(16))).min(RETRY_CEILING)
}
