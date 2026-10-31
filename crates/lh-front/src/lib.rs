//! lh's portable front end: the session as a value (`Core`), the screen it
//! is read on (`Local`), one `View` of the pair and its reducer (`Msg` in,
//! `Cmd` out), input values, the prompt, picks, Markdown, columns, the grid
//! projection and the semantic `Scene` both terminals and browsers render.
//! No host I/O, no clock, no paths; values come from `lh-core`.
#![deny(unreachable_pub, clippy::pub_use)]
pub mod env;
pub mod grid;
pub mod input;
pub mod line;
pub mod machine;
pub mod markdown;
pub mod pick;
pub mod prompt;
pub mod scene;
pub mod state;
pub mod view;
pub mod width;

// The names both renderers use most, at the root.
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use env::Env;
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use line::{CallStatus, Line, Link, RowKind, Spacing, Style, Tool};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use machine::{Cmd, Msg, Reply, TextEdit};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use scene::{
    Block, Cursor, Fill, Hit, HitKind, Row, SCHEMA, Scene, Size, Span, fixture, scene_to_text,
};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use state::{Core, Local, Token};
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use view::View;
