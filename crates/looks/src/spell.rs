//! The `spell` of a file: whether the draft's spelling is checked, and by
//! which dictionaries.
use lh_config::tree::{At, Tree, scalar};
use lh_core::error::Result;
use lh_front::spell::Spell;

/// The dictionaries one file may name.
const DICTIONARIES: usize = 8;

/// The bytes of a dictionary's name.
const NAME_BYTES: usize = 64;

/// How spelling is checked: `true` by what the machine has, `false` not at
/// all, and a record by the dictionaries it names.
pub(crate) fn spell(tree: &Tree) -> Result<Spell> {
    read(tree).map_err(|error| error.field("spell"))
}

fn read(tree: &Tree) -> Result<Spell> {
    let Some(found) = tree.find("spell")? else {
        return Ok(Spell::default());
    };
    let at = tree.input(found.at)?;

    match scalar(at.node) {
        Some("true") => return Ok(Spell::default()),
        Some("false") => {
            return Ok(Spell {
                on: false,
                ..Spell::default()
            });
        }
        Some(_) => return Err(tree.fail(at, "InvalidConfig", "`spell` is a boolean or a record")),
        None => {}
    }

    let mut spell = Spell::default();

    for (key, value) in tree.members(at)? {
        if scalar(key) != Some("dictionaries") {
            let reason = "the field of `spell` is dictionaries";

            return Err(tree.fail(value, "InvalidConfig", reason));
        }
        spell.dictionaries = names(tree, value)?;
    }

    Ok(spell)
}

/// The names of a list: each a file's name without its ending, and no path.
fn names(tree: &Tree, at: At<'_>) -> Result<Vec<String>> {
    let items = tree.items(at)?;

    if items.is_empty() || items.len() > DICTIONARIES {
        let reason = format!("name 1 to {DICTIONARIES} dictionaries, or leave the field out");

        return Err(tree.fail(at, "InvalidConfig", &reason));
    }

    (items.into_iter())
        .map(|at| {
            let at = tree.input(at)?;
            let name = tree.typed::<String>(at)?;
            let fits = (1..=NAME_BYTES).contains(&name.len())
                && (name.bytes()).all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));

            if !fits {
                let reason = "a dictionary is a name such as en_US, with no path and no ending";

                return Err(tree.fail(at, "InvalidConfig", reason));
            }
            Ok(name)
        })
        .collect()
}
