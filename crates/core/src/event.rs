//! Provider output observed while decoding a reply.
use serde::{Deserialize, Serialize};

/// Provider output is an observation interface, not the session's event schema.
/// Consumers ignore observations they do not display.
#[non_exhaustive]
#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Generating,
    Text { content: String },
    Reasoning { content: String, elapsed_ms: u64 },
}
