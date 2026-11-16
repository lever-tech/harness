//! The temporary directories beside the sessions: half a copy, a session
//! being deleted. `archive` is permanent and has its own module.
use lh_core::error::{Error, Fact, Result};
use lh_host::session::id;
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

/// How a copy that is not whole yet is named, beside the sessions.
pub(super) const FORK: &str = ".fork-";
/// How a session on its way out is named, beside the sessions.
pub(super) const DELETE: &str = ".delete-";

/// Where the copy of `id` is made under `root`.
pub(super) fn fork(root: &Path, id: &str) -> PathBuf {
    root.with_file_name(format!("{FORK}{id}"))
}

/// A new name beside `root` for a session being deleted. The name is
/// random, not the session's: a leftover must not make a later delete of
/// the same session fail with `AlreadyThere`.
pub(super) fn delete(root: &Path) -> Result<PathBuf> {
    Ok(root.with_file_name(format!("{DELETE}{}", id::new_id()?)))
}

/// Removes what a daemon that died while it copied or deleted left beside
/// the sessions of `root`. Only the daemon that owns the sessions writes
/// there, so at its start none is being made or removed.
pub(super) fn sweep(root: &Path) {
    let Some(beside) = root.parent() else {
        return;
    };
    let Ok(entries) = fs::read_dir(beside) else {
        return;
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(FORK) || name.starts_with(DELETE) {
            let _ = remove(&entry.path());
        }
    }
}

/// Removes the directory `path` whole. It does not follow symlinks. A path
/// already gone is success: a sweep may have removed it first.
pub(super) fn remove(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::from(error).with(Fact::Path(path.display().to_string()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_path_is_already_gone_and_a_file_is_not_a_directory() {
        let dir = lh_testkit::tempdir();
        let missing = dir.path().join("missing");
        remove(&missing).unwrap();

        let file = dir.path().join("file");
        fs::write(&file, "x").unwrap();
        let error = remove(&file).unwrap_err();
        assert!(error.report(false).contains("file"), "{error:?}");
    }
}
