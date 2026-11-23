//! One model call: a request, the reply that streams back, and the retries
//! of a transient failure inside the budget.
use super::{
    Delta, Effect, Exchange, Live, Machine, Now, Request, Sent, Stage,
    compact::{CompactMode, Compacting, overflow, paused},
    warm::{self, cut},
};
use crate::{
    record::{Outcome, Record},
    retry::{self, Retries},
};
use lh_core::{
    conversation::{Message, Role},
    error::{Error, Fact, Result},
    model::{ModelResult, Wire},
    record::{Attempt, Failure, Purpose},
    status::{Phase, Retry},
    time::Moment,
    usage::Speed,
};
use std::sync::Arc;

pub(super) enum RequestMode {
    Reply,
    Summary(Box<Compacting>),
    Warm,
}

impl RequestMode {
    fn purpose(&self) -> Purpose {
        match self {
            Self::Reply => Purpose::Reply,
            Self::Summary(_) => Purpose::Summary,
            Self::Warm => Purpose::Warm,
        }
    }
}

pub(super) struct Requesting {
    pub(super) id: u64,
    pub(super) mode: RequestMode,
    attempt: u32,
    retries: Retries,
    started: Moment,
}

pub(super) struct Backoff {
    pub(super) mode: RequestMode,
    pub(super) attempt: u32,
    pub(super) retries: Retries,
    pub(super) until: Moment,
    pub(super) retry_after: bool,
    pub(super) network_fault: bool,
    pub(super) offline_since: Option<Moment>,
    pub(super) error: Option<Error>,
}

impl Machine {
    /// Sends the context as it is now.
    pub(super) fn request(
        &mut self,
        mode: RequestMode,
        attempt: u32,
        retries: Retries,
        now: Now,
    ) -> Result<()> {
        let purpose = mode.purpose();

        if purpose == Purpose::Reply && !self.fits() {
            return self.finish(Outcome::Failed, Some(paused()), now);
        }

        let (frame, messages) = match &mode {
            RequestMode::Summary(compacting) => {
                let frame = compacting.frame.clone();
                let originals = compacting.messages.iter().cloned();
                let shared = originals.map(Arc::new);
                let messages: Vec<_> = shared.collect();

                (frame, messages)
            }
            // A warm sends the context as it is: the prefix the next reply
            // would send, for the least answer the provider takes.
            RequestMode::Warm => {
                let current = self.state.frame().expect("a warmable session has a frame");
                let frame = warm::frame(current);
                let slots = self.state.context().iter();
                let shared = slots.map(|slot| slot.message.clone());
                let messages = shared.collect();

                (frame, messages)
            }
            RequestMode::Reply => {
                let current = self.state.frame().expect("a turn has a frame");
                let frame = current.clone();
                let slots = self.state.context().iter();
                let shared = slots.map(|slot| slot.message.clone());
                let messages = shared.collect();

                (frame, messages)
            }
        };

        self.requests += 1;
        let id = self.requests;

        if let Some(ledger) = &mut self.ledger {
            ledger.requested(now.at, attempt);
        }

        let phase = match purpose {
            Purpose::Summary => Phase::Compacting,
            Purpose::Reply | Purpose::Warm => Phase::Requested,
        };
        self.phase(now, phase, None);

        self.stage = Stage::Request(Requesting {
            id,
            mode,
            attempt,
            retries,
            started: now.at,
        });

        let effort = match self.state.settings() {
            Some(settings) => settings.effort,
            None => self.config.default_effort,
        };
        let request = Request {
            purpose,
            frame,
            effort,
            messages,
            attempt,
        };
        self.effects.push(Effect::Request {
            id,
            request: Box::new(request),
        });

        Ok(())
    }

    /// Shows ordinary reply deltas; a summary stays hidden in its compacting
    /// phase, and what a warm reads is never shown.
    pub(super) fn delta(&mut self, request: u64, delta: Delta, now: Now) -> Result<()> {
        let Stage::Request(requesting) = &self.stage else {
            return Ok(());
        };

        if requesting.id != request || !matches!(requesting.mode, RequestMode::Reply) {
            return Ok(());
        }

        let phase = match delta {
            Delta::Reasoning(_) => Phase::Thinking,
            Delta::Text(_) | Delta::Call => Phase::Generating,
        };
        self.phase(now, phase, None);
        self.effects.push(Effect::Live(Live::Delta(delta)));

        Ok(())
    }

    /// Sends a retry only when the shared backoff deadline has arrived.
    /// If the deadline is an expired offline wait cap, fails cleanly without
    /// firing a doomed connect attempt.
    pub(super) fn tick(&mut self, now: Now) -> Result<()> {
        let backoff = match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Backoff(backoff) if now.at >= backoff.until => backoff,
            other => {
                self.stage = other;
                return Ok(());
            }
        };

        if backoff.offline_since.is_some() {
            let error = backoff.error.unwrap_or_else(|| Error::new("Offline"));
            return self.backoff_failed(backoff.mode, error, now);
        }

        self.request(backoff.mode, backoff.attempt, backoff.retries, now)
    }

    /// Updates connectivity state and adjusts any active network-fault backoff.
    pub(super) fn network(&mut self, online: bool, now: Now) -> Result<()> {
        self.online = online;

        let Stage::Backoff(mut backoff) = std::mem::replace(&mut self.stage, Stage::Idle) else {
            return Ok(());
        };

        // Never override provider faults, warm requests, or an explicit Retry-After.
        if !backoff.network_fault
            || backoff.retry_after
            || matches!(backoff.mode, RequestMode::Warm)
        {
            self.stage = Stage::Backoff(backoff);
            return Ok(());
        }

        if !online {
            if backoff.offline_since.is_none() {
                let remaining = backoff.retries.remaining_offline_ms(&self.config.retry);
                if remaining == 0 {
                    let error = backoff.error.unwrap_or_else(|| Error::new("Offline"));
                    return self.backoff_failed(backoff.mode, error, now);
                }

                backoff.offline_since = Some(now.at);
                backoff.until = now.at.after(remaining);
                self.phase(now, Phase::Offline, None);
            }

            self.stage = Stage::Backoff(backoff);
            return Ok(());
        }

        let was_offline = if let Some(since) = backoff.offline_since.take() {
            backoff.retries.add_paused(now.at.since(since));
            true
        } else {
            false
        };

        let delay = self.config.retry.reconnect_delay_ms(backoff.attempt);
        let target = now.at.after(delay);

        if !was_offline && target >= backoff.until {
            self.stage = Stage::Backoff(backoff);
            return Ok(());
        }

        if delay == 0 {
            return self.request(backoff.mode, backoff.attempt, backoff.retries, now);
        }

        backoff.until = target;
        if let Some(ledger) = &mut self.ledger {
            let retry = Retry {
                in_ms: delay,
                attempt: backoff.attempt,
            };
            ledger.retrying(now.at, retry);
        }

        self.stage = Stage::Backoff(backoff);
        Ok(())
    }

    fn backoff_failed(&mut self, mode: RequestMode, error: Error, now: Now) -> Result<()> {
        match mode {
            RequestMode::Reply => self.finish(Outcome::Failed, Some(error), now),
            RequestMode::Summary(compacting) => self.compact_failed(compacting, error, now),
            RequestMode::Warm => self.warmed(Some(error), now),
        }
    }

    /// Records the exchange once, then routes it to its purpose or the shared
    /// retry path. A stop wins over any content that arrived meanwhile.
    pub(super) fn replied(&mut self, request: u64, exchange: Exchange, now: Now) -> Result<()> {
        let requesting = match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Request(requesting) if requesting.id == request => requesting,
            other => {
                self.stage = other;
                return Ok(());
            }
        };

        let purpose = requesting.mode.purpose();
        let mut retries = requesting.retries;

        let Exchange {
            result,
            usage,
            content,
            reasoning,
            status,
            retry_after_ms,
            bytes,
            output_ms,
            answer_ms,
            request_id,
            cost_usd_estimate,
            cold_usd_estimate,
            sent,
        } = exchange;

        // A reply the context cannot take is a failed one, and a stop that
        // came while it streamed wins over whatever it brought.
        let result = match purpose {
            Purpose::Reply => result.and_then(|reply| {
                self.state.check_reply(&reply.message)?;

                Ok(reply)
            }),
            Purpose::Summary | Purpose::Warm => result,
        };
        let result = match self.stopping {
            true => Err(Error::new(Error::CANCELLED)),
            false => result,
        };
        let result = match &request_id {
            Some(id) => result.map_err(|e| e.with(Fact::Detail("request id", id.clone()))),
            None => result,
        };

        let cancelled = matches!(&result, Err(error) if error.name() == Error::CANCELLED);
        // A warm asks once: what did not reach the provider is no reason to
        // spend the prompt again.
        let warm = purpose == Purpose::Warm;
        let is_network = matches!(&result, Err(error) if retry::network_fault(error));
        let has_retry_after = retry_after_ms.is_some_and(|ms| ms > 0);
        let mut offline_pause = false;
        let wait = match &result {
            Err(error)
                if !cancelled && !warm && !overflow(error) && retry::transient(error, status) =>
            {
                if !self.online && is_network && !has_retry_after {
                    let remaining = retries.remaining_offline_ms(&self.config.retry);
                    if remaining > 0 && retries.budget_remaining(&self.config.retry, now.at) {
                        retries.mark_started(now.at);
                        offline_pause = true;
                        Some(remaining)
                    } else {
                        None
                    }
                } else {
                    retries.next(&self.config.retry, now.at, retry_after_ms)
                }
            }
            _ => None,
        };

        // A reply the budget cut is what a warm asked for: the provider kept
        // the prompt either way, so normalize it to success before recording.
        let cut_warm = warm && matches!(&result, Err(error) if cut(error));
        let Failure { error, detail, at } = match cut_warm {
            true => Failure::default(),
            false => Failure::of(&result),
        };
        let reply = result.as_ref().ok();
        let speed = reply.map(|reply| reply.speed);
        let timings = speed.filter(|speed| *speed != Speed::default());

        self.append(Record::Attempt(Attempt {
            purpose,
            attempt: requesting.attempt,
            http_status: status,
            error,
            detail,
            at,
            bytes,
            ms: now.at.since(requesting.started),
            retry_ms: wait,
            output_ms,
            answer_ms,
            usage,
            timings,
            body_sha256: sent.body_sha256.clone(),
            unsent_thinking: sent.unsent_thinking,
            cost_usd_estimate,
            cold_usd_estimate,
            ended_unix_ms: now.wall.millis(),
        }))?;

        let error = match result {
            Ok(reply) => {
                return match requesting.mode {
                    RequestMode::Reply => self.reply(reply, sent, now),
                    RequestMode::Summary(compacting) => {
                        self.summarized(compacting, reply.message, now)
                    }
                    // What a warm reads of the answer is nothing: only the
                    // prefix mattered, and it reached the provider.
                    RequestMode::Warm => self.warmed(None, now),
                };
            }
            Err(error) => error,
        };

        // What a broken stream showed stays, so the next attempt continues
        // from what the user saw. An empty reply showed nothing worth it.
        match purpose {
            Purpose::Reply => {
                let continues = wait.is_some() || cancelled;
                let empty = error.name() == Error::EMPTY_RESPONSE;
                let shown = !content.trim().is_empty();
                let kept = continues && !empty && self.keep_shown(content, reasoning, cancelled)?;

                if wait.is_some() && shown && !kept {
                    self.effects.push(Effect::Live(Live::Dropped));
                }
            }
            Purpose::Summary | Purpose::Warm => {}
        }

        match wait {
            Some(wait) => {
                let attempt = requesting.attempt + 1;

                if offline_pause {
                    self.phase(now, Phase::Offline, None);
                } else if let Some(ledger) = &mut self.ledger {
                    let retry = Retry {
                        in_ms: wait,
                        attempt,
                    };
                    ledger.retrying(now.at, retry);
                }

                self.stage = Stage::Backoff(Backoff {
                    mode: requesting.mode,
                    attempt,
                    retries,
                    until: now.at.after(wait),
                    retry_after: has_retry_after,
                    network_fault: is_network,
                    offline_since: offline_pause.then_some(now.at),
                    error: Some(error),
                });

                Ok(())
            }
            None => match requesting.mode {
                // A reply the budget cut is what a warm asked for: the
                // provider kept the prompt either way.
                RequestMode::Warm if cut_warm => self.warmed(None, now),
                RequestMode::Warm => self.warmed(Some(error), now),
                _ if cancelled => self.finish(Outcome::Cancelled, None, now),
                RequestMode::Reply
                    if overflow(&error)
                        && !self.summary_failed
                        && self.has_new_work()
                        && self.config.compact_threshold.is_some() =>
                {
                    self.start_compact(None, CompactMode::Forced, now)
                }
                RequestMode::Reply => self.finish(Outcome::Failed, Some(error), now),
                RequestMode::Summary(compacting) => self.compact_failed(compacting, error, now),
            },
        }
    }

    /// Records a normal answer and runs its calls, or continues with queued input.
    fn reply(&mut self, reply: ModelResult, sent: Sent, now: Now) -> Result<()> {
        let ModelResult {
            mut message,
            replaced,
            ..
        } = reply;

        // Where the reply came from and what came before it: its provider
        // state goes back only while that holds.
        if let Some(state) = &mut message.provider_state {
            let frame = self.state.frame().expect("a turn has a frame");

            state.endpoint.clone_from(&frame.endpoint);
            state.model.clone_from(&frame.model);
            state.prefix = sent.prefix;
        }

        let calls = message.tool_calls.clone();
        self.message(message)?;

        if !calls.is_empty() {
            return self.calls(calls, replaced, now);
        }

        // An answer ends the turn, unless the user said more meanwhile, or
        // an agent this session started may have more to say.
        if !self.state.queue().is_empty() {
            return self.step(now);
        }
        if self.state.children().is_empty() {
            return self.finish(Outcome::Completed, None, now);
        }

        self.rest(now)
    }

    /// Records a broken reply's text without calls. Anthropic keeps that text
    /// only on cancellation, when a new prompt will follow it.
    fn keep_shown(&mut self, content: String, reasoning: String, cancelled: bool) -> Result<bool> {
        let wire = self.state.frame().expect("a turn has a frame").wire;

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
        self.message(message)?;

        Ok(true)
    }
}
