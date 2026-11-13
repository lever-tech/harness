//! Host mount entries shared by the catalog and user completion.
use std::path::{Path, PathBuf};

/// Entries examined in one mount. Catalogs refuse overflow; completion stops.
pub(crate) const ENTRY_LIMIT: usize = 4096;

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
