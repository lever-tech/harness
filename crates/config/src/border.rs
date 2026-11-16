//! The `border` of a file: what the draft's border says of the session.
use crate::tree::{Tree, scalar};
use lh_core::error::Result;
use lh_front::border::Part;

/// The parts the file lists under `border`, in its order: the profile and
/// its effort where it says nothing, and none where the list is empty.
pub fn border(tree: &Tree) -> Result<Vec<Part>> {
    let Some(found) = tree.find("border")? else {
        return Ok(Part::unsaid());
    };
    let mut parts = Vec::new();

    for at in tree.items(found.at)? {
        let at = tree.input(at)?;
        let part = scalar(at.node).and_then(Part::named);

        match part.filter(|part| !parts.contains(part)) {
            Some(part) => parts.push(part),
            None => {
                let names: Vec<_> = Part::ALL.iter().map(|(_, name)| *name).collect();
                let reason = format!("a part of the border is one of {}, once", names.join(", "));

                return Err(tree.fail(at, "InvalidConfig", &reason));
            }
        }
    }

    Ok(parts)
}
