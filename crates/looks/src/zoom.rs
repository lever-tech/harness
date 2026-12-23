//! The `zoom` of a file: how much of a session the client shows when it
//! opens, before the person asks to see more or less of it.
use lh_config::tree::Tree;
use lh_core::error::Result;
use lh_front::zoom::Zoom;

/// How much the client shows: `zoom` as written, and the story where the
/// file says nothing.
pub(crate) fn zoom(tree: &Tree) -> Result<Zoom> {
    let Some(found) = tree.find("zoom")? else {
        return Ok(Zoom::default());
    };
    let at = tree.input(found.at)?;

    tree.typed::<Zoom>(at).map_err(|error| error.field("zoom"))
}
