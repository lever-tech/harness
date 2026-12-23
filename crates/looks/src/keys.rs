//! The `keys` of a file: key sequences and the commands of the client they
//! run.
//!
//! A sequence is one key or two, `ctrl+p` or `alt+g t`, and it is a row like
//! any other: a file rebinds it by naming another command, and unbinds it by
//! naming none, as `keys: {ctrl+s: ''}` does.
use lh_config::tree::Tree;
use lh_core::error::Result;
use std::collections::BTreeMap;

/// The bindings the file states: each key sequence as the client reads it,
/// and the command it runs. A file that says nothing binds none.
pub(crate) fn keys(tree: &Tree) -> Result<BTreeMap<String, String>> {
    let Some(found) = tree.find("keys")? else {
        return Ok(BTreeMap::new());
    };
    let at = tree.input(found.at)?;

    tree.typed::<BTreeMap<String, String>>(at)
        .map_err(|error| error.field("keys"))
}
