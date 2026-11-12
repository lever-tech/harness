//! Provider stream framing, decoding, visible deltas and accounting.
use crate::{host::Host, model::ModelRequest};
use lh_core::{
    error::{Error, Result},
    event::Event,
    time::Moment,
    wire::{
        Wire, anthropic, chat, responses,
        stream::{Exchange, Head, Reply, decode},
    },
};
use std::io::Read;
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
    fn provider_error(&self, error: Error, provider: lh_core::diagnostic::Provider) -> Error {
        self.host.provider_error(error, provider)
    }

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
#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::error::Fact;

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
        fn provider_error(&self, error: Error, provider: lh_core::diagnostic::Provider) -> Error {
            error.with(Fact::Provider(provider.sanitized(&[])))
        }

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
