//! The provider protocols. A profile speaks one wire: it turns the
//! conversation into a request body, and the reply stream back into a message.
pub mod chat;
pub mod responses;

use crate::{
    conversation::Message,
    error::{Error, Result},
    sse::{Event, Events},
    usage::{Speed, Usage},
};
use serde::{Deserialize, Serialize};
use std::io::BufRead;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Wire {
    #[default]
    ChatCompletions,
    OpenaiResponses,
}
impl Wire {
    /// Checks a recorded message's provider state. Only Responses keeps one.
    pub fn check(self, message: &Message) -> Result<()> {
        match self {
            Self::OpenaiResponses => responses::validate_replay(message),
            Self::ChatCompletions if message.provider_state.is_some() => {
                Err(Error::new("IncompatibleContinuation"))
            }
            Self::ChatCompletions => Ok(()),
        }
    }
    /// Body fields the harness writes itself; `extra_body` may not replace them.
    pub fn reserved(self, key: &str) -> bool {
        let fields = match self {
            Self::ChatCompletions => "messages stream_options max_tokens reasoning_effort",
            Self::OpenaiResponses => {
                "instructions input store include parallel_tool_calls max_output_tokens reasoning prompt_cache_key"
            }
        };
        let mut all = fields.split(' ').chain(["model", "stream", "tools"]);
        all.any(|field| field == key)
    }
}

/// Reasoning effort sent to the provider. `Default` is explicit: the parameter
/// is omitted, which is also what an absent profile default means. `Disabled`
/// is the wire's explicit `none`; models with mandatory reasoning reject it.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    #[serde(rename = "default")]
    Default,
    #[serde(rename = "none")]
    Disabled,
    Minimal,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
    Max,
}
impl Effort {
    /// The OpenAI-compatible vocabulary, in picker order.
    pub const ALL: [Self; 8] = [
        Self::Default,
        Self::Disabled,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|effort| effort.label() == value)
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Disabled => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
    pub fn wire(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            other => Some(other.label()),
        }
    }
}

/// A decoded reply.
#[derive(Debug)]
pub struct ModelResult {
    pub message: Message,
    pub usage: Option<Usage>,
    /// What the server timed; the turn adds what it measured.
    pub speed: Speed,
    pub replaced: Replaced,
}
/// Calls whose arguments `conversation::repair` replaced: ID, and why.
pub type Replaced = Vec<(String, String)>;

/// What a model stream means, one event at a time.
pub trait Decode {
    /// Bytes in the largest event.
    const LIMIT: usize;
    /// Takes one event. True at the stream's end marker.
    fn event(&mut self, event: Event) -> Result<bool>;
    /// The text and reasoning streamed so far.
    fn shown(&self) -> (&str, &str);
    /// Bytes streamed so far: of the answer (text and tool arguments), and of
    /// reasoning. They time the decode rate.
    fn streamed(&self) -> (usize, usize);
    /// The reply, once the end marker was seen.
    fn result(&self) -> Result<ModelResult>;
}
/// Feeds `input`'s events to `decoder` up to its end marker, calling `each`
/// after every event.
pub fn decode<D: Decode>(
    decoder: &mut D,
    input: impl BufRead,
    each: &mut dyn FnMut(&D) -> Result<()>,
) -> Result<()> {
    let mut events = Events::new(input, D::LIMIT);
    while let Some(event) = events.event()? {
        let done = decoder.event(event)?;
        each(decoder)?;
        if done {
            return events.finish();
        }
    }
    Ok(())
}

/// Decodes `input`, read `width` bytes at a time.
#[cfg(test)]
pub fn feed<D: Decode>(decoder: &mut D, input: &[u8], width: usize) -> Result<()> {
    let input = std::io::BufReader::with_capacity(width, input);
    decode(decoder, input, &mut |_| Ok(()))
}
