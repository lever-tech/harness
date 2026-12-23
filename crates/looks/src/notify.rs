//! The `notify` of a file: whether the client tells the person when a
//! session they are not looking at needs them.
use lh_config::tree::Tree;
use lh_core::error::Result;

/// Whether the client notifies: `notify` as written, and true where the
/// file says nothing.
pub(crate) fn notify(tree: &Tree) -> Result<bool> {
    let Some(found) = tree.find("notify")? else {
        return Ok(true);
    };
    let at = tree.input(found.at)?;

    tree.typed::<bool>(at)
        .map_err(|error| error.field("notify"))
}
