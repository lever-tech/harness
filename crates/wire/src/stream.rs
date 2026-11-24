//! Shared stream reconciliation, accounting and visible output.
use crate::{
    Decode, ModelResult,
    diagnostic::{self, ProviderKind},
    error::{Error, Fact, Result},
    event::Event,
    json,
    time::Moment,
    usage::Usage,
};
use std::{
    io::{BufReader, Read},
    time::Duration,
};

/// HTTP metadata, with no credential or native connection.
#[derive(Clone, Default)]
pub struct Head {
    pub status: u16,
    pub event_stream: bool,
    pub retry_after: Option<u64>,
    pub request_id: Option<String>,
    pub affinity: Option<String>,
}
/// `output_ms` and `answer_ms` give when all output, and the answer alone, first
/// and last grew, in ms since the call began.
pub struct Exchange {
    pub result: Result<ModelResult>,
    /// Completely framed accounting survives semantic reply errors. The same
    /// fact feeds the durable attempt, never guessed from output.
    pub usage: Option<Usage>,
    pub content: String,
    pub reasoning: String,
    pub status: u16,
    /// How long the provider asked to wait, after a 429 or 5xx.
    pub retry_after: Option<Duration>,
    pub bytes: usize,
    pub output_ms: Option<[u64; 2]>,
    pub answer_ms: Option<[u64; 2]>,
    /// The provider's name for the request, for its support.
    pub request_id: Option<String>,
    /// A routing token the response head carried, if its backend has one.
    pub affinity: Option<String>,
}

/// The engine-owned reader beneath the unchanged framing and decoder stack.
pub trait Reply: std::io::Read {
    /// Attaches only sanitized, allowlisted provider evidence.
    fn provider_error(&self, error: Error, provider: crate::diagnostic::Provider) -> Error;
    /// The received status and safe response headers.
    fn head(&self) -> Head;
    /// Bytes consumed from the transport body.
    fn bytes(&self) -> usize;
    /// The host clock at this point in decoding.
    fn now(&self) -> Moment;
    /// Publishes newly visible output.
    fn observe(&mut self, event: Event) -> Result<()>;
    /// Reports the first growth of tool arguments, independently of visible text.
    fn calling(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Reconciles one framed provider response and returns its evidence.
pub fn decode<D: Decode>(mut decoder: D, reply: &mut dyn Reply, started: Moment) -> Exchange {
    let head = reply.head();
    let mut retry_after = head
        .retry_after
        .filter(|_| diagnostic::honors_retry_after(head.status))
        .map(Duration::from_secs);
    let mut shown = (0, 0);
    let mut timed = Timed::default();
    let mut accounted = false;
    let mut calling = false;
    let result = match (head.status, head.event_stream) {
        (200, true) => {
            // Reading and observing borrow one response, never the engine or owner.
            // The framing reader invokes the callback after releasing its read.
            let mut reader = BufReader::new(&mut *reply);
            let result = crate::decode(&mut decoder, &mut reader, &mut |decoder, reader| {
                let reply = &mut **reader.get_mut();
                let now = reply.now();
                let first = timed.any.is_none();
                timed.saw(decoder.streamed(), now);
                if first && timed.any.is_some() {
                    reply.observe(Event::Generating)?;
                }
                if !calling && decoder.out().arguments > 0 {
                    reply.calling()?;
                    calling = true;
                }
                show(decoder, &mut shown, now.since(started), &mut |event| {
                    reply.observe(event)
                })
            });
            // Only protocol termination plus successful trailing framing
            // establishes billing. Rejection finality below is independent;
            // neither it nor the model layer owns a second usage fold.
            accounted = result.is_ok() && decoder.terminal();
            result
        }
        (status, _) => {
            let mut bytes = Vec::new();
            let read = reply.take(8 * 1024).read_to_end(&mut bytes);
            let mut provider = read
                .ok()
                .and_then(|_| json::value(&bytes).ok())
                .as_ref()
                .map(diagnostic::Provider::parse)
                .unwrap_or_default();
            let error = if status == 200 {
                Error::new("NotEventStream")
            } else {
                match provider.kind(status) {
                    Some(ProviderKind::Overflow) => {
                        retry_after = None;
                        Error::new(Error::CONTEXT_TOO_LARGE).with(Fact::Status(status))
                    }
                    Some(ProviderKind::Quota) => {
                        retry_after = None;
                        Error::new(Error::QUOTA_EXCEEDED).with(Fact::Status(status))
                    }
                    _ => {
                        let error = Error::new(Error::HTTP_STATUS).with(Fact::Status(status));
                        match retry_after {
                            Some(wait) => error
                                .with(Fact::Detail("retry after", format!("{}s", wait.as_secs()))),
                            None => error,
                        }
                    }
                }
            };
            provider.status = status;
            provider.request_id = head.request_id.clone().or(provider.request_id);
            Err(reply.provider_error(error, provider))
        }
    };
    // A provider's observed semantic end stays final even if its terminator,
    // trailing framing or read fails. Only that explicit decoder fact may
    // override a framing error; successful replies still require full framing.
    let result = match decoder.rejection() {
        Some(error) => Err(error),
        None => result.and_then(|()| decoder.result()),
    };
    let result = result.map_err(|error| {
        if error
            .facts()
            .iter()
            .any(|fact| matches!(fact, Fact::Provider(_)))
        {
            return error;
        }
        let mut provider = decoder.provider().cloned().unwrap_or_default();
        provider.status = head.status;
        provider.request_id = head.request_id.clone().or(provider.request_id);
        let error = if error.name() == Error::PROVIDER_ERROR {
            match provider.kind(head.status) {
                Some(ProviderKind::Overflow) => Error::new(Error::CONTEXT_TOO_LARGE),
                Some(ProviderKind::Quota) => Error::new(Error::QUOTA_EXCEEDED),
                Some(ProviderKind::Rejected) => Error::new(Error::PROVIDER_REJECTED),
                _ => error,
            }
        } else {
            error
        };
        reply.provider_error(error, provider)
    });
    let usage = accounted.then(|| decoder.usage().ok().flatten()).flatten();
    let (text, thought) = decoder.shown();
    let ms = |span: Option<(Moment, Moment)>| {
        span.map(|(first, last)| [first.since(started), last.since(started)])
    };
    Exchange {
        result,
        usage,
        content: text[..shown.0].into(),
        reasoning: thought[..shown.1].into(),
        status: head.status,
        retry_after,
        bytes: Reply::bytes(reply),
        output_ms: ms(timed.any),
        answer_ms: ms(timed.answer),
        request_id: head.request_id,
        affinity: head.affinity,
    }
}
#[derive(Default)]
struct Timed {
    seen: (usize, usize),
    any: Option<(Moment, Moment)>,
    answer: Option<(Moment, Moment)>,
}
impl Timed {
    /// Records the first and last growth of answer and reasoning.
    fn saw(&mut self, (answer, reasoning): (usize, usize), now: Moment) {
        let grow = |span: &mut Option<(Moment, Moment)>| span.get_or_insert((now, now)).1 = now;
        if answer > self.seen.0 {
            grow(&mut self.answer);
        }
        if (answer, reasoning) != self.seen {
            grow(&mut self.any);
        }
        self.seen = (answer, reasoning);
    }
}
/// Publishes only newly decoded visible text.
fn show(
    decoder: &impl Decode,
    (content, reasoning): &mut (usize, usize),
    elapsed_ms: u64,
    emit: &mut dyn FnMut(Event) -> Result<()>,
) -> Result<()> {
    let (text, thought) = decoder.shown();
    if thought.len() > *reasoning {
        emit(Event::Reasoning {
            content: thought[*reasoning..].into(),
            elapsed_ms,
        })?;
        *reasoning = thought.len();
    }
    if text.len() > *content {
        emit(Event::Text {
            content: text[*content..].into(),
        })?;
        *content = text.len();
    }
    Ok(())
}
