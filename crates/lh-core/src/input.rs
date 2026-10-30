//! Keys, pastes, and pointer events as values: what a terminal decodes, and
//! what a browser sends, so a front end acts on either. Decoding bytes is the
//! host's.

pub use crate::keys::{Code, Key};
use serde::{Deserialize, Serialize};

/// One thing that happened at the input: a key, a paste, or the pointer.
/// `Msg::Input` carries one, so it crosses as `{"key":{...}}`, `{"paste":…}`,
/// or `{"mouse":{...}}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Input {
    Key(Key),
    /// Pasted text, or `None` for a paste over the limit.
    Paste(Option<String>),
    /// The wheel, or the primary button pressed, dragged, or let go of on a
    /// cell of the screen, counted from the top left corner.
    Mouse(Mouse),
}

/// A pointer event: its kind and the cell it happened on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mouse {
    /// `WheelUp`, `WheelDown`, `Click`, `Drag`, or `Release` for the primary
    /// button, else `Other`.
    pub code: Code,
    pub column: usize,
    pub row: usize,
}
