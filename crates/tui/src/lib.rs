//! The terminal client, as values.
//!
//! [`app::App`] takes what happened and answers with a screen and what is
//! asked of the owner; whoever has the terminal reads its keys and paints.
//! What a session shows and what may be done to it is `lh-view`'s, which
//! every client shares. Here is what only a grid of cells has: a composer
//! that is laid out by hand and has its spelling checked, a [`menu::Menu`], a
//! [`keys::Keymap`], and a drag that selects text.
#![deny(unreachable_pub, clippy::pub_use)]

pub mod app;
pub mod composer;
pub mod composer_paint;
pub mod keys;
pub mod menu;

/// What a drag over the history selects, and the text it copies.
mod selection;
