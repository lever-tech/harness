//! Cache policy names and persisted refresh phases.
use serde::{Deserialize, Serialize};

/// Whether a real turn is still active or is waiting for another user request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Streaming,
    Idle,
}
