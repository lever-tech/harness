//! Host mount entries shared by the catalog and user completion.
use crate::file;
use lh_config::{layer::Mount, prompts};
use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
};

/// Entries examined in one mount. Catalogs refuse overflow; completion stops.
pub(crate) const ENTRY_LIMIT: usize = 4096;

/// Bytes of what one listing holds: past it, the listing stops.
const LIST_LIMIT: usize = 256 * 1024;

/// A plain file, or the `SKILL.md` of a directory. Links follow the mount's
/// read semantics; no directory traversal or file content is read here.
pub fn entry(path: &Path) -> Option<PathBuf> {
    let file = if path.is_dir() {
        path.join("SKILL.md")
    } else {
        path.to_path_buf()
    };
    file.is_file().then_some(file)
}

/// What a person can send along from `mounts`, by mount and then by name:
/// each as `MOUNT/PATH`, with the description it gives of itself, or none.
/// It is what can be read now, as far as that is cheap to tell: what
/// cannot be listed is left out, and the file itself is read when sent.
pub fn list(mounts: &BTreeMap<String, Mount>) -> Vec<(String, String)> {
    let mut files = Vec::new();
    let mut bytes = 0;

    for (mount, at) in mounts {
        let Ok(entries) = std::fs::read_dir(&at.dir) else {
            continue;
        };

        let mut found: Vec<_> = entries
            .take(ENTRY_LIMIT)
            .flatten()
            .filter_map(|entry| named(mount, &at.dir, &entry.path()))
            .collect();
        found.sort();

        for (name, relative) in found {
            let Some(about) = about(&at.dir, &relative) else {
                continue;
            };

            bytes += name.len() + about.len();
            if bytes > LIST_LIMIT {
                return files;
            }
            files.push((name, about));
        }
    }

    files
}

/// The name `load` reads the entry at `path` by, and its path in the mount.
fn named(mount: &str, root: &Path, path: &Path) -> Option<(String, PathBuf)> {
    let file = entry(path)?;
    let relative = file.strip_prefix(root).ok()?;

    let spelled = relative.to_str().filter(|path| !path.starts_with('.'))?;
    let name = format!("{mount}/{spelled}");

    lh_core::conversation::mounted(&name)?;
    Some((name, relative.into()))
}

/// What the file says it is for, empty when it does not say. None when
/// the mount does not give the file.
fn about(root: &Path, relative: &Path) -> Option<String> {
    let mut head = Vec::new();

    (file::within(root, relative).ok()?)
        .take(prompts::SKILL_HEAD as u64)
        .read_to_end(&mut head)
        .ok()?;

    let description = prompts::description(&head).ok().flatten();
    Some(description.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_config::layer::ModelAccess;
    use std::fs;

    #[test]
    fn a_listing_is_what_the_mounts_give_now() {
        let root = lh_testkit::tempdir();
        let at = |name: &str| root.path().join(name);

        for dir in ["skill/review", "skill/empty", "skill/.git", "prompts"] {
            fs::create_dir_all(at(dir)).unwrap();
        }
        let skill = "---\nname: review\ndescription: How a change\n  is reviewed.\n---\nRead it.";
        fs::write(at("skill/review/SKILL.md"), skill).unwrap();
        fs::write(at("skill/review/more.md"), "not listed").unwrap();
        fs::write(at("skill/notes.txt"), "plain").unwrap();
        fs::write(at("skill/.hidden"), "not listed").unwrap();
        fs::write(at("skill/.git/SKILL.md"), "not listed").unwrap();
        fs::write(at("prompts/fix.md"), "Fix it.").unwrap();

        // What a mount does not give is not offered.
        fs::write(at("secret"), "elsewhere").unwrap();
        std::os::unix::fs::symlink(at("secret"), at("prompts/leak.md")).unwrap();

        let mount = |dir: &str, model| {
            let dir = at(dir);
            Mount { dir, model }
        };
        let mounts = BTreeMap::from([
            ("skill".to_owned(), mount("skill", ModelAccess::Read)),
            ("prompts".to_owned(), mount("prompts", ModelAccess::None)),
            ("gone".to_owned(), mount("nowhere", ModelAccess::Read)),
        ]);

        let listed = list(&mounts);
        let pairs: Vec<_> = (listed.iter())
            .map(|(name, about)| (name.as_str(), about.as_str()))
            .collect();

        assert_eq!(
            pairs,
            [
                ("prompts/fix.md", ""),
                ("skill/notes.txt", ""),
                ("skill/review/SKILL.md", "How a change is reviewed."),
            ]
        );
    }
}
