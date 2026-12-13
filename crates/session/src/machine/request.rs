//! One model call: a request, the reply that streams back, and the retries
//! of a transient failure inside the budget.
use super::{
    Delta, Effect, Exchange, Interrupt, Live, Machine, Now, Request, Sent, Stage,
    compact::{AfterCompact, CompactMode, Compacting, overflow, paused},
    warm::{self, cut},
};
use crate::{
    fold::Withholding,
    record::{Outcome, Record, Standing, Withheld},
    retry::{self, Retries},
};
use lh_core::{
    compaction,
    conversation::{Message, ReasoningField, Replay, Role},
    error::{Error, Fact, Result},
    media::Media,
    model::ModelResult,
    record::{Attempt, Failure, Purpose},
    status::{Phase, Retry},
    time::Moment,
    usage::Speed,
};
use std::{collections::BTreeSet, sync::Arc};

/// What the model is told when the reply before its next request stopped
/// before it was complete: it goes on from what it already said instead of
/// starting over.
const CONTINUED: &str = "Your previous reply stopped before it was complete. \
                         Continue from where it stopped, without repeating what it already contains.";

/// The files a request carries, each once: two messages that carry one file
/// carry one file.
fn carried(messages: &[Arc<Message>]) -> Vec<Media> {
    let mut seen = BTreeSet::new();
    let files = messages.iter().flat_map(|message| &message.files);

    files
        .filter(|file| seen.insert(file.sha256.clone()))
        .cloned()
        .collect()
}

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

/// One model call across its attempts.
pub(super) struct Call {
    pub(super) mode: RequestMode,
    attempt: u32,
    retries: Retries,
}

impl From<RequestMode> for Call {
    fn from(mode: RequestMode) -> Self {
        Self {
            mode,
            attempt: 1,
            retries: Retries::default(),
        }
    }
}

pub(super) struct Requesting {
    pub(super) id: u64,
    pub(super) call: Call,
    started: Moment,
    streamed: bool,
    /// The files the request carried, each once: all a refusal may blame.
    carried: Vec<Media>,
}

pub(super) struct Backoff {
    pub(super) call: Call,
    pub(super) until: Moment,
    pub(super) retry_after: bool,
    /// The fault was the network's: a probe may pause the wait.
    network: bool,
    /// Since when the network is unreachable: a pause the elapsed budget
    /// does not count, bounded by `Budget::offline_ms`.
    offline: Option<Moment>,
    error: Error,
}

impl Backoff {
    /// The call again, its offline pause left out of its budget.
    pub(super) fn resume(mut self, now: Now) -> Call {
        if let Some(since) = self.offline {
            self.call.retries.add_paused(now.at.since(since));
        }
        self.call
    }
}

impl Machine {
    /// Sends the context as it is now.
    pub(super) fn request(&mut self, call: Call, now: Now) -> Result<()> {
        let purpose = call.mode.purpose();
        let attempt = call.attempt;

        if purpose == Purpose::Reply && !self.fits() {
            return self.finish(Outcome::Failed, Some(paused()), now);
        }

        // A reply that stopped short is gone on from, never left hanging: no
        // request ends with an assistant message the model did not finish.
        if purpose == Purpose::Reply {
            self.continue_partial()?;
        }

        let (frame, messages) = match &call.mode {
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

        // What the request carries of a file the provider refused: nothing,
        // and the words of what happened to it where it was.
        let messages: Vec<Arc<Message>> = messages
            .into_iter()
            .map(|message| self.without(message))
            .collect();
        let carried = carried(&messages);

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
            call,
            started: now.at,
            streamed: false,
            carried,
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

    /// Writes that the provider refused `files`, and sends the request once
    /// more without them. What goes again carries no file it refused; the
    /// attempt that answers it is what says whether the files were the cause.
    /// One refused the same way again releases them, and the turn ends with
    /// the error the request that carried them got.
    fn withhold(
        &mut self,
        attempted: Requesting,
        files: Vec<Media>,
        error: Error,
        now: Now,
    ) -> Result<()> {
        let failure = Failure::of::<()>(&Err(error.clone()));
        let detail = match failure.detail {
            Some(detail) => detail,
            None => failure.error.unwrap_or_default(),
        };

        self.append(Record::Withheld(Withheld { files, detail }))?;
        self.refusal = Some(error);

        let call = Call {
            mode: attempted.call.mode,
            attempt: attempted.call.attempt + 1,
            retries: attempted.call.retries,
        };

        self.request(call, now)
    }

    /// A message as a request sends it: one whose file a provider refused
    /// sends what happened to it instead, and the rest of its files as they
    /// were.
    fn without(&self, message: Arc<Message>) -> Arc<Message> {
        let said = |file: &Media| self.state.withheld(&file.sha256);
        let refused: Vec<(Media, Withholding)> = message
            .files
            .iter()
            .filter_map(|file| said(file).map(|said| (file.clone(), said)))
            .collect();

        if refused.is_empty() {
            return message;
        }

        let mut content = message.content.clone().unwrap_or_default();
        for (file, said) in &refused {
            let accepted = said.standing == Standing::Accepted;
            if !content.is_empty() {
                content.push('\n');
            }
            content.push_str(&file.withheld(&said.detail, accepted));
        }
        let files = message
            .files
            .iter()
            .filter(|file| said(file).is_none())
            .cloned()
            .collect();

        Arc::new(Message {
            content: Some(content),
            files,
            ..(*message).clone()
        })
    }

    /// Says in the conversation that the reply before it stopped short, so
    /// that the model goes on from it. A person's own message that follows
    /// says what to do, and needs no such word.
    fn continue_partial(&mut self) -> Result<()> {
        let Some(tail) = self.state.context().last() else {
            return Ok(());
        };
        let waits = tail.message.role == Role::Assistant && self.state.broken(tail.source);

        if !waits {
            return Ok(());
        }

        self.message(Message::note(CONTINUED.into()))?;

        Ok(())
    }

    /// Shows reply deltas, and a summary's as it is written while the phase
    /// stays compacting; the compaction's edit clears it, and its note opens
    /// to the whole text. What a warm reads is never shown.
    pub(super) fn delta(&mut self, request: u64, delta: Delta, now: Now) -> Result<()> {
        let Stage::Request(requesting) = &mut self.stage else {
            return Ok(());
        };

        if requesting.id != request {
            return Ok(());
        }

        let summary = match requesting.call.mode {
            RequestMode::Reply => false,
            RequestMode::Summary(_) => true,
            RequestMode::Warm => return Ok(()),
        };
        requesting.streamed = true;

        if !summary {
            let phase = match delta {
                Delta::Reasoning(_) => Phase::Thinking,
                Delta::Text(_) | Delta::Call(_) => Phase::Generating,
            };
            self.phase(now, phase, None);
        }
        self.effects.push(Effect::Live(Live::Delta(delta)));

        Ok(())
    }

    /// Sends a retry once its backoff is over. Paused offline, it asks
    /// whether the network is back instead, until the offline cap fails it.
    pub(super) fn tick(&mut self, now: Now) -> Result<()> {
        let mut backoff = match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Backoff(backoff) if now.at >= backoff.until => backoff,
            other => {
                self.stage = other;
                return Ok(());
            }
        };

        let Some(since) = backoff.offline else {
            return self.retry(backoff.call, now);
        };

        let Some(until) = self.pause_until(&backoff, since, now) else {
            return self.backoff_failed(backoff.call.mode, backoff.error, now);
        };

        backoff.until = until;
        self.effects.push(Effect::Probe);
        self.stage = Stage::Backoff(backoff);

        Ok(())
    }

    /// When a pause offline since `since` probes next, or `None` once the
    /// offline cap is spent.
    fn pause_until(&self, backoff: &Backoff, since: Moment, now: Now) -> Option<Moment> {
        let cap = backoff
            .call
            .retries
            .remaining_offline_ms(&self.config.retry);
        let left = cap.saturating_sub(now.at.since(since));

        (left > 0).then(|| now.at.after(left.min(retry::PROBE_MS)))
    }

    /// Whether the network is reachable, asked after a network fault: an
    /// unreachable one pauses the backoff, a returning one ends the pause.
    pub(super) fn probed(&mut self, online: bool, now: Now) -> Result<()> {
        let mut backoff = match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Backoff(backoff) if backoff.network => backoff,
            other => {
                self.stage = other;
                return Ok(());
            }
        };

        match (online, backoff.offline) {
            (false, None) => {
                let Some(until) = self.pause_until(&backoff, now.at, now) else {
                    return self.backoff_failed(backoff.call.mode, backoff.error, now);
                };

                backoff.offline = Some(now.at);
                backoff.until = until;
                self.phase(now, Phase::Offline, None);
                self.stage = Stage::Backoff(backoff);

                Ok(())
            }
            (true, Some(_)) => self.retry(backoff.resume(now), now),
            _ => {
                self.stage = Stage::Backoff(backoff);

                Ok(())
            }
        }
    }

    /// Sends a retry, settling any pending settings and queued prompts first
    /// for reply retries so they enter the next request non-intrusively.
    pub(super) fn retry(&mut self, call: Call, now: Now) -> Result<()> {
        if matches!(call.mode, RequestMode::Reply) {
            self.settle_settings()?;
            self.tell()?;
            self.deliver()?;

            if self.has_new_work()
                && let Some(focus) = self.pending_compact.take()
            {
                return self.start_compact(focus, CompactMode::Manual(AfterCompact::Step), now);
            }
        }

        self.request(call, now)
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

        let purpose = requesting.call.mode.purpose();
        let mut retries = requesting.call.retries;

        let Exchange {
            result,
            usage,
            content,
            reasoning,
            reasoning_field,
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
        let result = match self.interrupt != Interrupt::None {
            true => Err(Error::new(Error::CANCELLED)),
            false => result,
        };
        let result = match &request_id {
            Some(id) => result.map_err(|e| e.with(Fact::Detail("request id", id.clone()))),
            None => result,
        };

        let cancelled = matches!(&result, Err(error) if error.name() == Error::CANCELLED);
        // What the retry that left the refused files out got: one refused the
        // same way again was refused for something else, and the files go
        // again. A stop is no answer about them.
        let refused_again = !cancelled
            && status == 400
            && matches!(&result, Err(error) if error.name() == Error::PROVIDER_REJECTED);
        // A warm asks once: what did not reach the provider is no reason to
        // spend the prompt again.
        let warm = purpose == Purpose::Warm;
        let network = matches!(&result, Err(error) if retry::network_fault(error));
        let retry_after = retry_after_ms.is_some_and(|ms| ms > 0);
        let woke = match &result {
            Err(error) if !cancelled && !warm => retries.woke(error),
            _ => false,
        };
        let wait = match &result {
            Err(error) if cancelled || warm || overflow(error) => None,
            _ if woke => Some(0),
            // A reply that ended inside its reasoning is gone on from once,
            // with no wait: there is nothing to wait for, the model asked
            // again to finish what it had already thought.
            Err(error) if error.name() == Error::REASONING_ONLY => {
                if retries.continue_once() {
                    Some(0)
                } else {
                    None
                }
            }
            Err(error) if error.name() == Error::STALLED => {
                retries.stalled(&self.config.retry, now.at)
            }
            Err(error) if retry::transient(error, status) => {
                retries.next(&self.config.retry, now.at, retry_after_ms)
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
            attempt: requesting.call.attempt,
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
                return match requesting.call.mode {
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

        let forced_compact = matches!(requesting.call.mode, RequestMode::Reply)
            && !cancelled
            && wait.is_none()
            && overflow(&error)
            && !self.summary_failed
            && self.has_new_work()
            && self.config.compact_threshold.is_some();

        // What a reply showed before it stopped is progress: its text and its
        // reasoning are kept, and the next request goes on from them with a
        // note that says so (`continue_partial`). No request therefore ends
        // with an assistant message the model never finished. Only what was
        // shown and not kept, such as a name whose call never came, is
        // dropped.
        match purpose {
            Purpose::Reply => {
                let shown =
                    requesting.streamed || !content.trim().is_empty() || !reasoning.is_empty();
                let retrying = wait.is_some();
                let kept =
                    self.keep_partial(content, reasoning, reasoning_field, sent, retrying)?;

                if !kept && shown {
                    self.effects.push(Effect::Live(Live::Dropped));
                }
            }
            // A summary that stopped is written again from the start, or
            // given up: what it showed so far is not kept.
            Purpose::Summary => {
                if requesting.streamed {
                    self.effects.push(Effect::Live(Live::Dropped));
                }
            }
            Purpose::Warm => {}
        }

        // The files were not what it refused: they go again from the next
        // request, and the turn ends as the request that carried them did.
        if let Some(refusal) = self.refusal.take()
            && refused_again
        {
            return self.finish(Outcome::Failed, Some(refusal), now);
        }

        // A provider that refused a request for what it carried refuses every
        // request that carries it: the files no accepted request carried are
        // the ones to blame, and the request goes once more without them.
        let refused = error.name() == Error::PROVIDER_REJECTED && status == 400;
        let suspects = match wait.is_none() && !cancelled && refused && purpose == Purpose::Reply {
            true => self.state.unproven(&requesting.carried),
            false => Vec::new(),
        };
        if !suspects.is_empty() {
            return self.withhold(requesting, suspects, error, now);
        }

        match wait {
            Some(wait) => {
                let attempt = requesting.call.attempt + 1;
                let call = Call {
                    mode: requesting.call.mode,
                    attempt,
                    retries,
                };

                if wait == 0 {
                    return self.retry(call, now);
                }
                if let Some(ledger) = &mut self.ledger {
                    let retry = Retry {
                        in_ms: wait,
                        attempt,
                    };
                    ledger.retrying(now.at, retry);
                }
                if network {
                    self.effects.push(Effect::Probe);
                }

                self.stage = Stage::Backoff(Backoff {
                    call,
                    until: now.at.after(wait),
                    retry_after,
                    network,
                    offline: None,
                    error,
                });

                Ok(())
            }
            None => match requesting.call.mode {
                // A reply the budget cut is what a warm asked for: the
                // provider kept the prompt either way.
                RequestMode::Warm if cut_warm => self.warmed(None, now),
                RequestMode::Warm => self.warmed(Some(error), now),
                _ if cancelled => {
                    if self.steered() {
                        self.steer_on(now)
                    } else {
                        self.finish(Outcome::Cancelled, None, now)
                    }
                }
                RequestMode::Reply if forced_compact => {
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

        self.stamp(&mut message, &sent);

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
            if let Some(focus) = self.pending_compact.take() {
                self.settle_settings()?;

                if self.has_new_work() {
                    return self.start_compact(
                        focus,
                        CompactMode::Manual(AfterCompact::Finish),
                        now,
                    );
                }
            }

            return self.finish(Outcome::Completed, None, now);
        }

        self.rest(now)
    }

    /// Where the reply came from and what came before it: its provider state
    /// goes back only while that holds.
    fn stamp(&mut self, message: &mut Message, sent: &Sent) {
        let Some(state) = &mut message.provider_state else {
            return;
        };
        let frame = self.state.frame().expect("a turn has a frame");

        state.endpoint.clone_from(&frame.endpoint);
        state.model.clone_from(&frame.model);
        state.prefix.clone_from(&sent.prefix);
    }

    /// Records what a reply that never came whole showed: its text and its
    /// reasoning, so that the next request goes on from it. The calls it was
    /// streaming are not kept: their arguments are incomplete.
    fn keep_partial(
        &mut self,
        content: String,
        reasoning: String,
        field: Option<ReasoningField>,
        sent: Sent,
        retrying: bool,
    ) -> Result<bool> {
        let text = (!content.trim().is_empty()).then_some(content);
        let reasoning = (!reasoning.is_empty()).then_some(reasoning);

        if text.is_none() && reasoning.is_none() {
            return Ok(false);
        }

        // A server that names its reasoning text reads it back under that
        // name: the field the text streamed in is all that a reply which never
        // ended can say of what it needs back. A wire that cannot replay
        // unsigned reasoning keeps the text alone.
        let state = match (field, reasoning.is_some()) {
            (Some(field), true) => {
                let frame = self.state.frame().expect("a turn has a frame");
                let mut replay = Replay::new(frame.wire, Vec::new());

                replay.reasoning_field = Some(field);

                Some(replay)
            }
            _ => None,
        };

        let mut message = Message {
            content: text,
            reasoning,
            provider_state: state,
            ..Message::text(Role::Assistant, String::new())
        };

        // A retry the kept output would push out of the window could not be
        // sent at all, so that output gives way to the retry. A turn that
        // ends here keeps it either way: compacting can still make room.
        let tokens = compaction::estimate(std::slice::from_ref(&message));

        if retrying && !self.fits_with(tokens) {
            return Ok(false);
        }

        self.stamp(&mut message, &sent);
        self.message(message)?;

        Ok(true)
    }
}
