//! lh's portable front end: the session as a value (`Core`), the screen it
//! is read on (`Local`), one `View` of the pair and its reducer (`Msg` in,
//! `Cmd` out), input values, the prompt, picks, Markdown, columns, the grid
//! projection for terminals and typed `Ui`/`Doc` packets for both surfaces.
//! No host I/O, no clock, no paths; values come from `lh-core`.
#![deny(unreachable_pub, clippy::pub_use)]
mod continuation;
pub mod env;
pub mod grid;
pub mod input;
pub mod line;
pub mod machine;
pub mod markdown;
pub mod pick;
pub mod projection;
pub mod prompt;
pub mod replay;
pub mod router;
mod rows;
pub mod state;
mod text_replay;
pub mod view;
pub mod width;

// These are the names both renderers use most, so they sit at the root.
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use env::Env;
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use grid::{Cursor, Fill, Frame, FrameRow, Size, Span};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use line::{CallStatus, Line, Link, RowKind, Spacing, Style, Tool};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use machine::{Cmd, Msg, Reply, TextEdit};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use projection::{Act, Doc, Packet, Ui};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use rows::Rows;
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use state::{Core, Local, Token};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use view::View;

#[cfg(test)]
mod observer_tests;

#[cfg(test)]
mod replay_tests;

#[cfg(test)]
mod queued_tests;
