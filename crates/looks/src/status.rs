//! The `status` of a file: what each side of the status bar says.
use lh_config::tree::{Tree, scalar};
use lh_core::error::Result;
use lh_front::border::{Part, Status};

/// The parts the file lists under `status.left` and `status.right`, in its
/// order; a side it does not name keeps what it says by default.
pub(crate) fn status(tree: &Tree) -> Result<Status> {
    let mut status = Status::default();
    let Some(found) = tree.find("status")? else {
        return Ok(status);
    };
    let mut seen = Vec::new();

    for (key, value) in tree.members(found.at)? {
        let side = match scalar(key) {
            Some("left") => &mut status.left,
            Some("right") => &mut status.right,
            _ => {
                let reason = "a side of the status bar is left or right";

                return Err(tree.fail(value, "InvalidConfig", reason));
            }
        };
        side.clear();

        for at in tree.items(value)? {
            let at = tree.input(at)?;
            let part = scalar(at.node).and_then(Part::named);

            match part.filter(|part| !seen.contains(part)) {
                Some(part) => {
                    seen.push(part.clone());
                    side.push(part);
                }
                None => {
                    let names: Vec<_> = Part::ALL.iter().map(|(_, name)| *name).collect();
                    let reason = format!(
                        "a part of the status bar is one of {}, or a shell's variable, as `$cwd` or `$SHELL.NAME`, once",
                        names.join(", ")
                    );

                    return Err(tree.fail(at, "InvalidConfig", &reason));
                }
            }
        }
    }

    Ok(status)
}
