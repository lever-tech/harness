//! Keys, pastes, and pointer events as values: what a terminal decodes and
//! what a browser sends, so a front end acts on either. Decoding bytes belongs
//! to the host.

use lh_core::keys::{Code, Key};
use serde::{Deserialize, Serialize};

/// One event at the input: a key, a paste, or the pointer. `Msg::Input`
/// carries it to a front end.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Input {
    Key(Key),
    /// The pasted text, or `None` when the paste goes over the limit.
    Paste(Option<String>),
    /// The wheel, or the primary button pressed, dragged, or released on a
    /// cell of the screen. Cells count from the top left corner.
    Mouse(Mouse),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mouse {
    /// The code is `WheelUp`, `WheelDown`, `Click`, `Drag`, or `Release` for
    /// the primary button, else `Other`.
    pub code: Code,
    pub column: usize,
    pub row: usize,
}
