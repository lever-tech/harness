//! Private HTTP backend for a same-user authenticated TLS proxy. No TLS or
//! authentication is implemented here; the private socket prevents bypass by
//! other OS users. Same-user host programs remain trusted.
use lh_core::error::{Error, Result};
use lh_host::{
    file::{self, Directory},
    socket::{PrivateSocket, safe_ancestors},
};
use std::{fs, os::unix::fs::MetadataExt, path::Path};

/// Binds the backend at `path`, whose parent must be this user's own 0700
/// directory below stable ancestors, under the lock `<name>.lock` beside it.
pub fn bind(path: &Path) -> Result<PrivateSocket> {
    let absolute = file::absolute(path)?;
    let parent = absolute.parent().ok_or(Error::new("InvalidPath"))?;
    let name = absolute
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(Error::new("InvalidPath"))?;
    // Refuse a linked final parent before canonicalizing trusted aliases
    // such as /var -> /private/var. No existing permissions are repaired.
    let original = Directory::open(parent)?;
    let parent = fs::canonicalize(original.path())?;
    let directory = Directory::open(&parent)?;
    if fs::symlink_metadata(&parent)?.mode() & 0o7777 != 0o700 {
        return Err(Error::new("UnsafePermissions"));
    }
    safe_ancestors(&parent)?;
    PrivateSocket::bind(directory, name, &format!("{name}.lock"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn linked_parents_and_lock_files_are_refused_without_following_them() {
        let tmp = lh_testkit::tempdir();
        let private = tmp.path().join("private");
        Directory::create(&private).unwrap();
        let linked = tmp.path().join("linked");
        symlink(&private, &linked).unwrap();
        assert!(bind(&linked.join("http.sock")).is_err());
        assert!(!private.join("http.sock").exists());
        assert!(!private.join("http.sock.lock").exists());

        let other = tmp.path().join("kept");
        fs::write(&other, "unchanged").unwrap();
        let lock = private.join("http.sock.lock");
        symlink(&other, &lock).unwrap();
        assert!(bind(&private.join("http.sock")).is_err());
        assert!(
            fs::symlink_metadata(&lock)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&other).unwrap(), "unchanged");
        assert!(!private.join("http.sock").exists());
    }

    #[test]
    fn a_private_parent_below_a_replaceable_ancestor_is_refused_without_repair() {
        let tmp = lh_testkit::tempdir();
        let private = tmp.path().join("private");
        Directory::create(&private).unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(
            bind(&private.join("http.sock")).err().unwrap().name(),
            "UnsafePermissions"
        );
        assert_eq!(fs::metadata(tmp.path()).unwrap().mode() & 0o7777, 0o777);
        assert!(!private.join("http.sock").exists());
        assert!(!private.join("http.sock.lock").exists());
    }

    #[test]
    fn links_regular_files_and_nonprivate_parents_are_refused_without_repair() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("http.sock");
        let other = tmp.path().join("other");
        fs::write(&other, "kept").unwrap();
        symlink(&other, &path).unwrap();
        assert_eq!(bind(&path).err().unwrap().name(), "UnsafePermissions");
        assert!(
            fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        fs::remove_file(&path).unwrap();
        fs::write(&path, "not a socket").unwrap();
        assert_eq!(bind(&path).err().unwrap().name(), "UnsafePermissions");
        assert_eq!(fs::read_to_string(&path).unwrap(), "not a socket");
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            bind(&tmp.path().join("new.sock")).err().unwrap().name(),
            "UnsafePermissions"
        );
        assert_eq!(fs::metadata(tmp.path()).unwrap().mode() & 0o7777, 0o755);
    }
}
