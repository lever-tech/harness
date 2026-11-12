//! Provider stream framing, decoding, visible deltas and accounting.
use crate::{
    host::{Head, Host, Reply},
    model::{Exchange, ModelRequest, provider_line},
};
use lh_core::{
    error::{Error, Fact, Result},
    event::Event,
    json,
    time::Moment,
    wire::{self, Decode, Wire, anthropic, chat, responses},
};
use std::{
    io::{BufReader, Read},
    time::Duration,
};
/// Total transport bytes; decoder output has its own smaller limits.
pub const STREAM_LIMIT: usize = 256 * 1024 * 1024;

pub(crate) fn attempt(host: &mut dyn Host, request: ModelRequest<'_>) -> Exchange {
    let wire = request.wire;
    let started = host.now();
    let exchange = host.post(request).map(|head| {
        let mut reply = Pump {
            host: &mut *host,
            head,
            buffered: Vec::new(),
            at: 0,
            bytes: 0,
        };
        match wire {
            Wire::ChatCompletions => decode::<chat::Decoder>(&mut reply, started),
            Wire::OpenaiResponses => decode::<responses::Decoder>(&mut reply, started),
            Wire::AnthropicMessages => decode::<anthropic::Decoder>(&mut reply, started),
        }
    });
    // A decoder may stop before transport EOF (including error bodies).
    // Releasing its bounded producer is mandatory before another job.
    host.close();
    let exchange = exchange.unwrap_or_else(|error| Exchange {
        result: Err(error),
        usage: None,
        content: String::new(),
        reasoning: String::new(),
        status: 0,
        retry_after: None,
        bytes: 0,
        output_ms: None,
        answer_ms: None,
        request_id: None,
        affinity: None,
    });
    host.metering(exchange.usage);
    exchange
}
/// A mailbox wake is handled inside the pending read, so partial SSE framing
/// and decoder state remain on the same stack. Never synthesize read errors.
struct Pump<'a> {
    host: &'a mut dyn Host,
    head: Head,
    buffered: Vec<u8>,
    at: usize,
    bytes: usize,
}
impl Read for Pump<'_> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        while self.at == self.buffered.len() {
            let Some(bytes) = self.host.read()? else {
                return Ok(0);
            };
            (self.buffered, self.at) = (bytes, 0);
        }
        let n = output.len().min(self.buffered.len() - self.at);
        output[..n].copy_from_slice(&self.buffered[self.at..self.at + n]);
        self.at += n;
        self.bytes += n;
        Ok(n)
    }
}
impl Reply for Pump<'_> {
    fn head(&self) -> Head {
        self.head.clone()
    }
    fn bytes(&self) -> usize {
        self.bytes
    }
    fn now(&self) -> Moment {
        self.host.now()
    }
    fn observe(&mut self, event: Event) -> Result<()> {
        self.host.observe(event)
    }
}
fn decode<D: Decode + Default>(reply: &mut dyn Reply, started: Moment) -> Exchange {
    let head = reply.head();
    let retry_after = head
        .retry_after
        .filter(|_| matches!(head.status, 429 | 500..=599))
        .map(Duration::from_secs);
    let mut decoder = D::default();
    let mut shown = (0, 0);
    let mut timed = Timed::default();
    let mut accounted = false;
    let result = match (head.status, head.event_stream) {
        (200, true) => {
            // Reading and observing borrow one response, never the engine or owner.
            // The framing reader invokes the callback after releasing its read.
            let mut reader = BufReader::new(&mut *reply);
            let result = wire::decode(&mut decoder, &mut reader, &mut |decoder, reader| {
                let reply = &mut **reader.get_mut();
                let now = reply.now();
                let first = timed.any.is_none();
                timed.saw(decoder.streamed(), now);
                if first && timed.any.is_some() {
                    reply.observe(Event::Generating)?;
                }
                show(decoder, &mut shown, now.since(started), &mut |event| {
                    reply.observe(event)
                })
            });
            // Only protocol termination plus successful trailing framing
            // establishes billing. Rejection finality below is independent;
            // neither it nor the model layer owns a second usage fold.
            accounted = result.is_ok() && decoder.terminal();
            match decoder.failure().and_then(provider_line) {
                Some(line) => reply
                    .observe(Event::Warning {
                        content: format!("provider: {line}"),
                    })
                    .and(result),
                None => result,
            }
        }
        (status, _) => {
            let mut bytes = Vec::new();
            let read = reply.take(8 * 1024).read_to_end(&mut bytes);
            let error = if status == 200 {
                Error::new("NotEventStream")
            } else {
                let error = Error::new("HttpStatus").with(Fact::Status(status));
                match retry_after {
                    Some(wait) => {
                        error.with(Fact::Detail("retry after", format!("{}s", wait.as_secs())))
                    }
                    None => error,
                }
            };
            if read.is_ok()
                && let Some(line) = provider_said(&bytes)
            {
                // Classify overflow without persisting provider text, which
                // can echo credentials or user input.
                let lower = line.to_ascii_lowercase();
                let overflow = matches!(status, 400 | 413 | 422)
                    && lower.contains("context")
                    && ["length", "window", "exceed", "too long"]
                        .iter()
                        .any(|word| lower.contains(word));
                let error = if overflow {
                    Error::new("ContextTooLarge").with(Fact::Status(status))
                } else {
                    error
                };
                reply
                    .observe(Event::Warning {
                        content: format!("provider {status}: {line}"),
                    })
                    .and(Err(error))
            } else {
                Err(error)
            }
        }
    };
    // A provider's observed semantic end stays final even if its terminator,
    // trailing framing or read fails. Only that explicit decoder fact may
    // override a framing error; successful replies still require full framing.
    let result = match decoder.rejection() {
        Some(error) => Err(error),
        None => result.and_then(|()| decoder.result()),
    };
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
pub fn provider_said(bytes: &[u8]) -> Option<String> {
    const TEXT: usize = 1024;
    let said = match json::value(bytes) {
        Ok(value) => {
            let error = value.get("error");
            let fields = [error.and_then(|error| error.get("message")), error];
            (fields
                .into_iter()
                .chain([value.get("message"), value.get("detail")]))
            .flatten()
            .find_map(serde_json::Value::as_str)?
            .to_owned()
        }
        Err(_) if bytes.len() <= TEXT => std::str::from_utf8(bytes).ok()?.to_owned(),
        Err(_) => return None,
    };
    provider_line(&said)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FailingReply(std::io::Cursor<Vec<u8>>);
    impl Read for FailingReply {
        fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
            if output.is_empty() {
                return Ok(0);
            }
            if self.0.position() == self.0.get_ref().len() as u64 {
                return Err(Error::new("ScriptedReadFailure").into());
            }
            self.0.read(output)
        }
    }
    impl Reply for FailingReply {
        fn head(&self) -> Head {
            Head {
                status: 200,
                event_stream: true,
                ..Head::default()
            }
        }
        fn bytes(&self) -> usize {
            self.0.position() as usize
        }
        fn now(&self) -> Moment {
            Moment::default()
        }
        fn observe(&mut self, _: Event) -> Result<()> {
            Ok(())
        }
    }

    /// What `wire`'s decoder makes of `raw` when the read after it fails.
    fn failed_read(wire: Wire, raw: String) -> (String, bool) {
        let mut reply = FailingReply(std::io::Cursor::new(raw.into_bytes()));
        let at = Moment::default();
        let exchange = match wire {
            Wire::ChatCompletions => decode::<chat::Decoder>(&mut reply, at),
            Wire::OpenaiResponses => decode::<responses::Decoder>(&mut reply, at),
            Wire::AnthropicMessages => decode::<anthropic::Decoder>(&mut reply, at),
        };
        let name = exchange.result.unwrap_err().name().to_owned();
        (name, exchange.usage.is_some())
    }

    #[test]
    fn a_read_failure_without_semantic_rejection_never_admits_reply_or_usage() {
        for wire in Wire::ALL {
            let (prefix, terminal) = crate::tests::normal_tool_reply(wire);
            for raw in [prefix.clone(), prefix + &terminal] {
                let failed = failed_read(wire, raw);
                assert_eq!(failed, ("ScriptedReadFailure".into(), false), "{wire:?}");
            }
        }
    }

    #[test]
    fn a_read_failure_preserves_known_rejection_but_never_trusts_usage() {
        for &(wire, reason, rejection) in crate::tests::SEMANTIC_ENDS {
            let (prefix, terminal) = crate::tests::capped_reply(wire, reason);
            let cut = match wire {
                Wire::OpenaiResponses => "ScriptedReadFailure",
                _ => rejection,
            };
            for (raw, expected) in [(prefix.clone(), cut), (prefix + &terminal, rejection)] {
                let failed = failed_read(wire, raw);
                assert_eq!(failed, (expected.into(), false), "{wire:?}: {reason}");
            }
        }
    }
}
