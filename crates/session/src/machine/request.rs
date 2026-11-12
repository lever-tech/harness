//! One model call: a request, the reply that streams back, and the retries
//! of a transient failure inside the budget.
use super::{Delta, Effect, Exchange, Live, Machine, Now, Request, Sent, Stage};
use crate::{
    record::{Outcome, Record},
    retry::{self, Retries},
};
use lh_core::{
    conversation::{Message, Role},
    error::{Error, Fact, Result},
    record::{Attempt, Failure},
    status::{Phase, Retry},
    time::Moment,
    usage::Speed,
    wire::{ModelResult, Wire},
};

#[derive(Clone, Copy)]
pub(super) struct Requesting {
    pub(super) id: u64,
    attempt: u32,
    retries: Retries,
    started: Moment,
}

#[derive(Clone, Copy)]
pub(super) struct Backoff {
    attempt: u32,
    retries: Retries,
    pub(super) until: Moment,
}

impl Machine {
    /// Sends the context as it is now.
    pub(super) fn request(&mut self, attempt: u32, retries: Retries, now: Now) -> Result<()> {
        let frame = self.state.frame().expect("a turn has a frame").clone();
        let messages = (self.state.context().iter())
            .map(|slot| slot.message.clone())
            .collect();

        self.requests += 1;
        let id = self.requests;

        if let Some(ledger) = &mut self.ledger {
            ledger.requested(now.at);
        }
        self.stage = Stage::Request(Requesting {
            id,
            attempt,
            retries,
            started: now.at,
        });
        self.effects.push(Effect::Request {
            id,
            request: Box::new(Request {
                frame,
                messages,
                attempt,
            }),
        });

        Ok(())
    }

    pub(super) fn delta(&mut self, request: u64, delta: Delta, now: Now) -> Result<()> {
        if !self.awaits(request) {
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

    pub(super) fn tick(&mut self, now: Now) -> Result<()> {
        let Stage::Backoff(backoff) = self.stage else {
            return Ok(());
        };
        if now.at < backoff.until {
            return Ok(());
        }

        self.request(backoff.attempt, backoff.retries, now)
    }

    pub(super) fn replied(&mut self, request: u64, exchange: Exchange, now: Now) -> Result<()> {
        if !self.awaits(request) {
            return Ok(());
        }
        let Stage::Request(requesting) = self.stage else {
            return Ok(());
        };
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
            sent,
        } = exchange;

        // A reply the context cannot take is a failed one, and a stop that
        // came while it streamed wins over whatever it brought.
        let result = result.and_then(|reply| {
            self.state.check_reply(&reply.message)?;
            Ok(reply)
        });
        let result = match self.stopping {
            true => Err(Error::new(Error::CANCELLED)),
            false => result,
        };
        let result = match &request_id {
            Some(id) => result.map_err(|e| e.with(Fact::Detail("request id", id.clone()))),
            None => result,
        };

        let cancelled = matches!(&result, Err(error) if error.name() == Error::CANCELLED);
        let wait = match &result {
            Err(error) if !cancelled && retry::transient(error, status) => {
                retries.next(&self.config.retry, now.at, retry_after_ms)
            }
            _ => None,
        };

        let Failure { error, detail, at } = Failure::of(&result);
        let timings = (result.as_ref().ok())
            .map(|reply| reply.speed)
            .filter(|speed| *speed != Speed::default());

        self.append(Record::Attempt(Attempt {
            summary: false,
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
        }))?;

        let error = match result {
            Ok(reply) => return self.reply(reply, sent, now),
            Err(error) => error,
        };

        // What a broken stream showed stays, so the next attempt continues
        // from what the user saw. An empty reply showed nothing worth it.
        let continues = wait.is_some() || cancelled;
        let empty = error.name() == Error::EMPTY_RESPONSE;
        let shown = !content.trim().is_empty();
        let kept = continues && !empty && self.keep_shown(content, reasoning, cancelled)?;

        if wait.is_some() && shown && !kept {
            self.effects.push(Effect::Live(Live::Dropped));
        }

        match wait {
            Some(wait) => {
                let attempt = requesting.attempt + 1;

                if let Some(ledger) = &mut self.ledger {
                    let retry = Retry {
                        in_ms: wait,
                        attempt,
                        of: 0,
                    };
                    ledger.retrying(now.at, retry);
                }
                self.stage = Stage::Backoff(Backoff {
                    attempt,
                    retries,
                    until: now.at.after(wait),
                });
                Ok(())
            }
            None if cancelled => self.finish(Outcome::Cancelled, None, now),
            None => self.finish(Outcome::Failed, Some(error), now),
        }
    }

    fn awaits(&self, request: u64) -> bool {
        matches!(&self.stage, Stage::Request(requesting) if requesting.id == request)
    }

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
            return self.batch(&calls, &replaced, now);
        }

        // An answer ends the turn, unless the user said more meanwhile.
        if self.deliver()? {
            return self.request(1, Retries::default(), now);
        }
        self.finish(Outcome::Completed, None, now)
    }

    /// Records the text a broken reply showed. Its calls are never kept.
    /// Claude refuses a request that ends in its own reply, so there the
    /// text stays only when the user stopped: the next prompt follows it.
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
