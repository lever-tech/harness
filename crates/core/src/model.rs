//! Which wire a model speaks and what a call to it returned.
use crate::{
    conversation::Assistant,
    usage::{Speed, Usage},
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Wire {
    #[default]
    ChatCompletions,
    OpenaiResponses,
    AnthropicMessages,
    GeminiInteractions,
}
impl Wire {
    /// Every wire, in the order a picker offers them.
    pub const ALL: [Self; 4] = [
        Self::ChatCompletions,
        Self::OpenaiResponses,
        Self::AnthropicMessages,
        Self::GeminiInteractions,
    ];
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat_completions",
            Self::OpenaiResponses => "openai_responses",
            Self::AnthropicMessages => "anthropic_messages",
            Self::GeminiInteractions => "gemini_interactions",
        }
    }
    /// Efforts the wire takes: Claude has no `none` or `minimal`; Gemini
    /// Interactions takes `minimal`, `low`, `medium`, `high`, `xhigh` plus `default`.
    pub fn efforts(self) -> &'static [Effort] {
        match self {
            Self::AnthropicMessages => &Effort::ANTHROPIC,
            Self::GeminiInteractions => &Effort::GEMINI,
            _ => &Effort::ALL,
        }
    }
}

/// Provider-specific wire dialect layered on top of a base `Wire`: thinking
/// transport, session/affinity headers, and compatibility quirks. Auto-detected
/// from the HTTPS endpoint host when unset, or declared explicitly in config so
/// proxies, gateways, and offline tests get identical behavior.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Dialect {
    #[default]
    Standard,
    Gemini,
    #[serde(rename = "opencode")]
    OpenCode,
    #[serde(rename = "chatgpt")]
    ChatGpt,
}
impl Dialect {
    /// Every dialect, in documentation order.
    pub const ALL: [Self; 4] = [Self::Standard, Self::Gemini, Self::OpenCode, Self::ChatGpt];

    pub fn is_standard(&self) -> bool {
        *self == Self::Standard
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Gemini => "gemini",
            Self::OpenCode => "opencode",
            Self::ChatGpt => "chatgpt",
        }
    }

    /// Whether this dialect is valid on `wire`.
    pub fn valid_for(self, wire: Wire) -> bool {
        match self {
            Self::Standard => true,
            Self::Gemini | Self::OpenCode => wire == Wire::ChatCompletions,
            Self::ChatGpt => wire == Wire::OpenaiResponses,
        }
    }

    /// Infers the dialect from `wire` and an HTTPS `endpoint` host. Plaintext
    /// `http://` endpoints never auto-detect vendor dialects so credentials and
    /// routing tokens are not implicitly attached over unencrypted links.
    pub fn detect(wire: Wire, endpoint: &str) -> Self {
        match (wire, crate::url::backend_host(endpoint).as_deref()) {
            (Wire::ChatCompletions, Some(crate::url::GEMINI_HOST)) => Self::Gemini,
            (Wire::ChatCompletions, Some("opencode.ai")) => Self::OpenCode,
            (Wire::OpenaiResponses, Some("chatgpt.com")) => Self::ChatGpt,
            _ => Self::Standard,
        }
    }
}
/// How long a provider keeps a prompt it has seen, counted from when it
/// last saw it. Claude is asked for it; elsewhere it is what a person
/// states of the provider.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub enum CacheTtl {
    #[serde(rename = "5m")]
    FiveMinutes,
    #[default]
    #[serde(rename = "1h")]
    OneHour,
}
impl CacheTtl {
    pub fn millis(self) -> u64 {
        match self {
            Self::FiveMinutes => 5 * 60_000,
            Self::OneHour => 60 * 60_000,
        }
    }
}

/// Reasoning effort sent to the provider. `Default` is explicit: the parameter
/// is omitted, as an absent profile default does. `Disabled` is the wire's
/// explicit `none`; models with mandatory reasoning reject it.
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
    /// Claude's vocabulary, in picker order.
    pub(crate) const ANTHROPIC: [Self; 6] = [
        Self::Default,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];
    /// Gemini Interactions vocabulary, in picker order.
    pub(crate) const GEMINI: [Self; 6] = [
        Self::Default,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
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

#[derive(Debug)]
pub struct ModelResult {
    pub message: Assistant,
    pub usage: Option<Usage>,
    /// What the server timed; the turn adds what it measured.
    pub speed: Speed,
    pub replaced: Replaced,
}
/// Calls whose arguments `conversation::repair` replaced: ID, and why.
pub type Replaced = Vec<(String, String)>;

#[cfg(test)]
mod tests {
    include!("model/tests.rs");
}
