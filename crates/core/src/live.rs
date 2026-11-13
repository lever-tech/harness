//! The importance of a rendered note.
use serde::{Deserialize, Serialize};

/// How loudly a `note` shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Warning,
    Detail,
}
