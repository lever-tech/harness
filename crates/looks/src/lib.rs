//! What a configuration file says of a client: how it looks, how much of a
//! session it shows, whether it notifies, whether spelling is checked, the
//! keys it binds, and what the status bar says.
//!
//! The file is one, and `lh-config` reads its tree and owns its vocabulary.
//! What a value means to a screen is read here, by clients alone: the owner
//! of the sessions draws nothing and knows none of it.
#![deny(unreachable_pub, clippy::pub_use)]

mod keys;
mod notify;
mod spell;
mod status;
#[cfg(test)]
mod tests;
mod theme;
mod zoom;

use lh_config::tree::Tree;
use lh_core::error::{Error, Result};
use lh_front::{border::Status, notify::Notify, spell::Spell, theme::Theme, zoom::Zoom};
use std::collections::BTreeMap;

/// What a file says of a client. A field the file leaves out has the value
/// of `Looks::default()`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Looks {
    pub theme: Theme,
    pub status: Status,
    pub notify: Notify,
    /// Each key sequence as the client reads it, and the command it runs.
    pub keys: BTreeMap<String, String>,
    pub zoom: Zoom,
    pub spell: Spell,
}

impl Looks {
    /// What the file says, or the first thing wrong in it.
    pub fn read(tree: &Tree) -> Result<Self> {
        Ok(Self {
            theme: theme::theme(tree)?,
            status: status::status(tree)?,
            notify: notify::notify(tree)?,
            keys: keys::keys(tree)?,
            zoom: zoom::zoom(tree)?,
            spell: spell::spell(tree)?,
        })
    }
}

/// Everything wrong in what the file says of a client. `bind` says whether a
/// client can bind the keys the file states.
pub fn check(
    tree: &Tree,
    bind: impl FnOnce(&BTreeMap<String, String>) -> Result<()>,
) -> Vec<Error> {
    let keys = keys::keys(tree).and_then(|keys| bind(&keys).map_err(|error| error.field("keys")));

    [
        theme::theme(tree).err(),
        status::status(tree).err(),
        notify::notify(tree).err(),
        zoom::zoom(tree).err(),
        spell::spell(tree).err(),
        keys.err(),
    ]
    .into_iter()
    .flatten()
    .collect()
}
