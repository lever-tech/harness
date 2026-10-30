//! Private HTTP backend for a same-user authenticated TLS proxy. No TLS or
//! authentication is implemented here; the private socket prevents bypass by
//! other OS users. Same-user host programs remain trusted.
use crate::{
    error::{Error, Result},
    file::{self, Directory, Open},
};
use std::{
    fs::{self, File},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{FileTypeExt, MetadataExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::Path,
};

pub struct Bound {
    pub listener: UnixListener,
    directory: Directory,
    held: File,
    name: String,
    dev: u64,
    ino: u64,
}
impl Bound {
    pub fn bind(path: &Path) -> Result<Self> {
        let absolute = file::absolute(path)?;
        let parent = absolute.parent().ok_or(Error::new("InvalidPath"))?;
        let name = absolute
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(Error::new("InvalidPath"))?
            .to_owned();
        if name.is_empty() {
            return Err(Error::new("InvalidPath"));
        }
        // Refuse a linked final parent before canonicalizing trusted aliases
        // such as /var -> /private/var. No existing permissions are repaired.
        let original = Directory::open(parent)?;
        let parent = fs::canonicalize(original.path())?;
        let directory = Directory::open(&parent)?;
        let meta = fs::symlink_metadata(&parent)?;
        if meta.mode() & 0o7777 != 0o700 {
            return Err(Error::new("UnsafePermissions"));
        }
        safe_ancestors(&parent)?;
        let path = parent.join(&name);
        if path.as_os_str().as_bytes().len() >= 104 {
            return Err(Error::new("InvalidPath"));
        }
        // Invalid existing names fail before even creating our lock file.
        match owned_socket(&path) {
            Ok(_) => {}
            Err(error) if error.name() == "FileNotFound" => {}
            Err(error) => return Err(error),
        }
        let held = directory.file(&format!("{name}.lock"), Open::Either)?;
        if !file::lock(&held)? {
            return Err(Error::new("SocketInUse"));
        }
        match owned_socket(&path) {
            Ok(before) => {
                // Even a listener that ignores our lock must never be
                // unlinked. Nonblocking connect treats a full/live backlog
                // as live; only ECONNREFUSED establishes a stale socket.
                if !refused(&path)? {
                    return Err(Error::new("SocketInUse"));
                }
                let after = owned_socket(&path)?;
                if (before.dev(), before.ino()) != (after.dev(), after.ino()) {
                    return Err(Error::new("SocketChanged"));
                }
                directory.remove(&name)?;
            }
            Err(error) if error.name() == "FileNotFound" => {}
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(&path)?;
        let meta = owned_socket(&path)?;
        let bound = Self {
            listener,
            directory,
            held,
            name,
            dev: meta.dev(),
            ino: meta.ino(),
        };
        // Until chmod, the owned 0700 parent keeps the new socket private.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let meta = owned_socket(&path)?;
        if meta.mode() & 0o7777 != 0o600 || (meta.dev(), meta.ino()) != (bound.dev, bound.ino) {
            return Err(Error::new("UnsafePermissions"));
        }
        Ok(bound)
    }
}
impl Drop for Bound {
    fn drop(&mut self) {
        let path = self.directory.path().join(&self.name);
        if fs::symlink_metadata(path)
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == (self.dev, self.ino))
        {
            let _ = self.directory.remove(&self.name);
        }
        file::unlock(&self.held);
    }
}
/// A private final directory is not enough below a foreign/writable
/// ancestor: another user could replace its pathname between bind/chmod.
/// Root/current-user ancestors and sticky shared roots keep that name stable.
pub(super) fn safe_ancestors(parent: &Path) -> Result<()> {
    // SAFETY: geteuid takes no pointers and has no memory effects.
    let uid = unsafe { libc::geteuid() };
    for path in parent.ancestors().skip(1) {
        // Root cannot be renamed or replaced by any other user, even when a
        // sandbox gives it an unusual owner or mode.
        if path.parent().is_none() {
            continue;
        }
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_dir()
            || (meta.uid() != 0 && meta.uid() != uid)
            || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)
        {
            return Err(Error::new("UnsafePermissions"));
        }
    }
    Ok(())
}
fn owned_socket(path: &Path) -> Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path)?;
    // SAFETY: geteuid takes no pointers and has no memory effects.
    if !meta.file_type().is_socket() || meta.uid() != unsafe { libc::geteuid() } {
        return Err(Error::new("UnsafePermissions"));
    }
    Ok(meta)
}
fn refused(path: &Path) -> Result<bool> {
    #[cfg(target_os = "linux")]
    let flags = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = libc::SOCK_STREAM;
    // SAFETY: socket creates a new descriptor and takes no pointers.
    let fd = unsafe { libc::socket(libc::AF_UNIX, flags, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: this is the sole owner of the successfully created descriptor.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    // SAFETY: only this owned descriptor's close-on-exec flag is changed.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    stream.set_nonblocking(true)?;
    // SAFETY: sockaddr_un is a plain C struct; zero initialization is valid.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= address.sun_path.len() {
        return Err(Error::new("InvalidPath"));
    }
    for (to, from) in address.sun_path.iter_mut().zip(bytes) {
        *to = *from as libc::c_char;
    }
    let length =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    #[cfg(target_os = "macos")]
    {
        address.sun_len = length as u8;
    }
    // SAFETY: one initialized address with an exact in-bounds length, and an
    // owned nonblocking socket. No pointer is retained by connect.
    let connected =
        unsafe { libc::connect(fd, (&address as *const libc::sockaddr_un).cast(), length) };
    if connected == 0 {
        return Ok(false);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ECONNREFUSED) => Ok(true),
        Some(libc::EINPROGRESS | libc::EAGAIN) => Ok(false),
        _ => Err(error.into()),
    }
}

pub fn peer(stream: &UnixStream) -> Result<()> {
    #[cfg(target_os = "linux")]
    let uid = {
        // SAFETY: ucred is a plain C integer struct with a valid zero value.
        let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of_val(&credentials) as libc::socklen_t;
        // SAFETY: valid connected socket and correctly sized writable fields.
        if unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut credentials as *mut libc::ucred).cast(),
                &mut len,
            )
        } != 0
            || len as usize != std::mem::size_of_val(&credentials)
        {
            return Err(Error::new("InvalidPeer"));
        }
        credentials.uid
    };
    #[cfg(target_os = "macos")]
    let uid = {
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: a valid socket and writable uid/gid values.
        if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
            return Err(Error::new("InvalidPeer"));
        }
        uid
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    return Err(Error::new("PeerUnsupported"));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        // SAFETY: geteuid takes no pointers and has no memory effects.
        if uid != unsafe { libc::geteuid() } {
            return Err(Error::new("InvalidPeer"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn private_socket_permissions_identity_cleanup_and_same_uid_peer() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("http.sock");
        let bound = Bound::bind(&path).unwrap();
        assert_eq!(fs::symlink_metadata(&path).unwrap().mode() & 0o7777, 0o600);
        let _client = UnixStream::connect(&path).unwrap();
        let (stream, _) = bound.listener.accept().unwrap();
        peer(&stream).unwrap();
        assert_eq!(Bound::bind(&path).err().unwrap().name(), "SocketInUse");
        drop(bound);
        assert!(!path.exists());
        // The private persistent lock is reused, not replaced/unlinked.
        let bound = Bound::bind(&path).unwrap();
        drop(bound);
    }

    #[test]
    fn a_live_listener_without_our_lock_is_never_unlinked() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("http.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let before = fs::symlink_metadata(&path).unwrap();
        assert_eq!(Bound::bind(&path).err().unwrap().name(), "SocketInUse");
        assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), before.ino());
        drop(listener);
        let bound = Bound::bind(&path).unwrap();
        assert_eq!(fs::symlink_metadata(&path).unwrap().mode() & 0o7777, 0o600);
        drop(bound);
    }

    #[test]
    fn linked_parents_and_lock_files_are_refused_without_following_them() {
        let tmp = crate::test_support::tempdir();
        let private = tmp.path().join("private");
        Directory::create(&private).unwrap();
        let linked = tmp.path().join("linked");
        symlink(&private, &linked).unwrap();
        assert!(Bound::bind(&linked.join("http.sock")).is_err());
        assert!(!private.join("http.sock").exists());
        assert!(!private.join("http.sock.lock").exists());

        let other = tmp.path().join("kept");
        fs::write(&other, "unchanged").unwrap();
        let lock = private.join("http.sock.lock");
        symlink(&other, &lock).unwrap();
        assert!(Bound::bind(&private.join("http.sock")).is_err());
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
        let tmp = crate::test_support::tempdir();
        let private = tmp.path().join("private");
        Directory::create(&private).unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(
            Bound::bind(&private.join("http.sock"))
                .err()
                .unwrap()
                .name(),
            "UnsafePermissions"
        );
        assert_eq!(fs::metadata(tmp.path()).unwrap().mode() & 0o7777, 0o777);
        assert!(!private.join("http.sock").exists());
        assert!(!private.join("http.sock.lock").exists());
    }

    #[test]
    fn cleanup_never_unlinks_a_replacement_at_the_same_path() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("http.sock");
        let bound = Bound::bind(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let replacement = UnixListener::bind(&path).unwrap();
        let before = fs::symlink_metadata(&path).unwrap();
        drop(bound);
        let after = fs::symlink_metadata(&path).unwrap();
        assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
        let _client = UnixStream::connect(&path).unwrap();
        let (stream, _) = replacement.accept().unwrap();
        peer(&stream).unwrap();
    }

    #[test]
    fn links_regular_files_and_nonprivate_parents_are_refused_without_repair() {
        let tmp = crate::test_support::tempdir();
        let path = tmp.path().join("http.sock");
        let other = tmp.path().join("other");
        fs::write(&other, "kept").unwrap();
        symlink(&other, &path).unwrap();
        assert_eq!(
            Bound::bind(&path).err().unwrap().name(),
            "UnsafePermissions"
        );
        assert!(
            fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        fs::remove_file(&path).unwrap();
        fs::write(&path, "not a socket").unwrap();
        assert_eq!(
            Bound::bind(&path).err().unwrap().name(),
            "UnsafePermissions"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "not a socket");
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            Bound::bind(&tmp.path().join("new.sock"))
                .err()
                .unwrap()
                .name(),
            "UnsafePermissions"
        );
        assert_eq!(fs::metadata(tmp.path()).unwrap().mode() & 0o7777, 0o755);
    }
}
