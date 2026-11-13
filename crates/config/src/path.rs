//! Lexical configuration path operations; no host I/O.
use lh_core::error::{Error, Result};
use std::path::{Component, Path, PathBuf};

/// The directory of the file at `path`, which its relative paths resolve
/// against.
pub fn base(path: &Path) -> Result<&Path> {
    path.parent().ok_or(Error::new("InvalidPath"))
}

/// `path` against `base`, with `.` and `..` folded away lexically: no file
/// is read, so a link is not followed.
pub fn resolve(base: &Path, path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(Error::new("InvalidPath"));
    }
    let mut result = PathBuf::new();
    for part in base.join(path).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            other => result.push(other.as_os_str()),
        }
    }
    Ok(result)
}
