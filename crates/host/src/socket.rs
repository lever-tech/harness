//! Private Unix sockets: one listener per name, owned by this user, mode
//! 0600, guarded by a lock file beside it; a peer check that refuses any
//! other user; and a connect with a deadline. The runtime and serve's
//! proxy backend both bind and connect through here. The socket separates
//! OS users, not trusted host commands running with this user's access.
mod watch;
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use watch::{LockWatch, Watch};

use crate::{
    clock::Clock,
    file::{self, Directory, Open},
};
use lh_core::error::{Error, Result};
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
    time::Duration,
};

/// Bytes of `sockaddr_un.sun_path` on macOS, its terminator included; Linux
/// has 108. Longer names are refused rather than truncated by `bind`.
const PATH_LIMIT: usize = 104;

/// A bound private socket. Dropping it unlinks the name only while it is
/// still this socket, then releases the lock.
pub struct PrivateSocket {
    pub listener: UnixListener,
    directory: Directory,
    held: File,
    name: String,
    dev: u64,
    ino: u64,
}
impl PrivateSocket {
    /// Binds `name` in `directory` under the lock file `lock` beside it.
    /// `SocketInUse` when another holds the lock or a listener that ignores
    /// it still answers: such a socket is never unlinked. An owned socket
    /// that refuses connections is stale and replaced.
    pub fn bind(directory: Directory, name: &str, lock: &str) -> Result<Self> {
        let path = directory.path().join(name);
        if name.is_empty() || path.as_os_str().as_bytes().len() >= PATH_LIMIT {
            return Err(Error::new("SocketPathLimit"));
        }
        // An invalid existing name fails before even creating the lock file.
        match owned(&path) {
            Ok(_) => {}
            Err(error) if error.name() == Error::FILE_NOT_FOUND => {}
            Err(error) => return Err(error),
        }
        let held = directory.file(lock, Open::Either)?;
        if !file::lock(&held)? {
            return Err(Error::new("SocketInUse"));
        }
        match owned(&path) {
            Ok(before) => {
                // Only ECONNREFUSED establishes a stale socket: a full or
                // live backlog is a listener that ignores the lock.
                if !refused(&path)? {
                    return Err(Error::new("SocketInUse"));
                }
                let after = owned(&path)?;
                if (before.dev(), before.ino()) != (after.dev(), after.ino()) {
                    return Err(Error::new("SocketChanged"));
                }
                directory.remove(name)?;
            }
            Err(error) if error.name() == Error::FILE_NOT_FOUND => {}
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(&path)?;
        let meta = owned(&path)?;
        let bound = Self {
            listener,
            directory,
            held,
            name: name.into(),
            dev: meta.dev(),
            ino: meta.ino(),
        };
        // Until chmod, the private parent keeps the new socket private.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let meta = owned(&path)?;
        if meta.mode() & 0o7777 != 0o600 || (meta.dev(), meta.ino()) != (bound.dev, bound.ino) {
            return Err(Error::new("UnsafePermissions"));
        }
        Ok(bound)
    }
    /// Watch the bound identities and every ancestor pathname. Registration
    /// checks the held directory/socket again, closing the bind/watch race.
    pub fn watch(&self) -> Result<Watch> {
        Watch::new(
            self.directory.path(),
            self.directory.identity()?,
            &self.directory.path().join(&self.name),
            (self.dev, self.ino),
        )
    }
    /// Unlinks the name now, if it is still this socket; the lock stays held.
    pub fn remove(&self) {
        let path = self.directory.path().join(&self.name);
        if fs::symlink_metadata(path)
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == (self.dev, self.ino))
        {
            let _ = self.directory.remove(&self.name);
        }
    }
}
impl Drop for PrivateSocket {
    fn drop(&mut self) {
        self.remove();
        file::unlock(&self.held);
    }
}

/// A private final directory is not enough below a foreign or writable
/// ancestor: another user could replace its pathname between bind and
/// chmod. Root and current-user ancestors and sticky shared roots keep that
/// name stable.
pub fn safe_ancestors(parent: &Path) -> Result<()> {
    let uid = euid();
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

/// The metadata of `path` when it is a socket this user owns, never
/// following a link.
pub fn owned(path: &Path) -> Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_socket() || meta.uid() != euid() {
        return Err(Error::new("UnsafePermissions"));
    }
    Ok(meta)
}

/// Refuses a peer that is not this user.
pub fn peer(stream: &UnixStream) -> Result<()> {
    #[cfg(target_os = "linux")]
    let uid = credentials(stream)?.uid;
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
        if uid != euid() {
            return Err(Error::new("InvalidPeer"));
        }
        Ok(())
    }
}

// One Linux credential read implementation serves both the production UID
// permission check and the test-only process identity query.
#[cfg(target_os = "linux")]
fn credentials(stream: &UnixStream) -> Result<libc::ucred> {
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
    Ok(credentials)
}

/// The current process serving an owned same-user runtime socket, for native
/// test cleanup/measurement only. Never trusts a PID file or cached identity;
/// connection failure, unsupported credentials and PID0/1 return none.
#[cfg(any(test, feature = "testing"))]
pub fn runtime_pid(path: &Path) -> Option<libc::pid_t> {
    owned(path).ok()?;
    let stream = connect(path, Duration::from_secs(1)).ok()?;
    peer(&stream).ok()?;
    #[cfg(target_os = "linux")]
    let pid = credentials(&stream).ok()?.pid;
    #[cfg(target_os = "macos")]
    let pid = {
        let mut pid: libc::pid_t = 0;
        let mut length = std::mem::size_of_val(&pid) as libc::socklen_t;
        // SAFETY: connected owned socket and correctly sized PID storage.
        if unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut length,
            )
        } != 0
            || length as usize != std::mem::size_of_val(&pid)
        {
            return None;
        }
        pid
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        (pid > 1).then_some(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// A blocking stream connected to `path` within `wait`: a full listener
/// backlog never leaves the caller in a connect syscall. A refused connect
/// keeps its OS error (`ECONNREFUSED`); a wait that runs out is `Timeout`.
/// A Linux full backlog returns transient EAGAIN to discovery's existing
/// bounded retry, not an unconnected stream or another local retry loop.
pub fn connect(path: &Path, wait: Duration) -> Result<UnixStream> {
    let clock = Clock::default();
    let deadline = clock.now() + wait;
    let stream = start(path)?;
    let fd = stream.as_raw_fd();
    loop {
        let remaining = deadline.saturating_duration_since(clock.now());
        if remaining.is_zero() {
            return Err(Error::new("Timeout"));
        }
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        let millis = remaining.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
        // SAFETY: one initialized writable pollfd, bounded millisecond wait.
        let status = unsafe { libc::poll(&mut poll, 1, millis) };
        if status < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if status == 0 {
            continue;
        }
        let mut error: libc::c_int = 0;
        let mut length = std::mem::size_of_val(&error) as libc::socklen_t;
        // SAFETY: valid socket and correctly sized writable integer/length.
        if unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                (&mut error as *mut libc::c_int).cast(),
                &mut length,
            )
        } != 0
        {
            return Err(io::Error::last_os_error().into());
        }
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error).into());
        }
        stream.set_nonblocking(false)?;
        return Ok(stream);
    }
}

/// Whether nothing listens at `path`: only a refused connect says so; a
/// connect that succeeds or waits on a full backlog is a live listener.
fn refused(path: &Path) -> Result<bool> {
    match start(path) {
        Ok(_) => Ok(false),
        Err(error)
            if error
                .facts()
                .contains(&lh_core::error::Fact::Os(libc::EAGAIN)) =>
        {
            Ok(false)
        }
        Err(error)
            if error
                .facts()
                .contains(&lh_core::error::Fact::Os(libc::ECONNREFUSED)) =>
        {
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

/// A nonblocking connect to `path` begun: connected or in progress.
fn start(path: &Path) -> Result<UnixStream> {
    #[cfg(target_os = "linux")]
    let flags = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = libc::SOCK_STREAM;
    // SAFETY: socket returns a fresh descriptor and takes no pointers.
    let fd = unsafe { libc::socket(libc::AF_UNIX, flags, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: socket succeeded; this is its sole owning Rust wrapper.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    // SAFETY: fcntl changes only this valid socket's descriptor flags.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    stream.set_nonblocking(true)?;
    // SAFETY: sockaddr_un is a plain C address structure; all-zero is valid
    // initialization before setting the family, path and platform length.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(Error::new("SocketPathLimit"));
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
    // SAFETY: correctly initialized AF_UNIX address and exact in-bounds size;
    // connect retains no pointer.
    let status =
        unsafe { libc::connect(fd, (&address as *const libc::sockaddr_un).cast(), length) };
    if status != 0 {
        let error = io::Error::last_os_error();
        // EAGAIN on a full Linux Unix backlog did not start a connection.
        // Only EINPROGRESS may be completed by polling SO_ERROR.
        if error.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(error.into());
        }
    }
    Ok(stream)
}

fn euid() -> u32 {
    // SAFETY: geteuid takes no pointers and has no memory effects.
    unsafe { libc::geteuid() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn bind(path: &Path) -> Result<PrivateSocket> {
        let directory = Directory::open(path.parent().unwrap())?;
        let name = path.file_name().unwrap().to_str().unwrap();
        PrivateSocket::bind(directory, name, &format!("{name}.lock"))
    }

    #[test]
    fn path_notifications_detect_socket_replacement_and_ancestor_rename_without_polling() {
        let notified = |watcher: &Watch| {
            assert!(
                crate::clock::Wake::new()
                    .unwrap()
                    .wait(Some(watcher.fd()), Some(lh_testkit::HANG)),
                "missing kernel path notification"
            );
        };
        let tmp = lh_testkit::tempdir();
        let root = tmp.path().join("root");
        Directory::create(&root).unwrap();
        let path = root.join("runtime.sock");
        let socket = bind(&path).unwrap();
        let watcher = socket.watch().unwrap();
        assert!(
            watcher.valid(),
            "a live listener's watch constructs successfully"
        );
        let meta = fs::symlink_metadata(&path).unwrap();
        assert_eq!(watcher.identity(&path), Some((meta.dev(), meta.ino())));
        fs::write(root.join("sibling"), b"unrelated").unwrap();
        notified(&watcher);
        assert!(watcher.valid(), "an unrelated sibling is not invalidation");
        fs::remove_file(&path).unwrap();
        notified(&watcher);
        assert!(
            !watcher.valid(),
            "socket unlink invalidates the captured name"
        );
        drop(watcher);
        drop(socket);
        let socket = bind(&path).unwrap();
        let watcher = socket.watch().unwrap();
        assert!(watcher.valid());
        fs::remove_file(&path).unwrap();
        let replacement = UnixListener::bind(&path).unwrap();
        notified(&watcher);
        assert!(!watcher.valid(), "socket replacement is not adopted");
        drop(socket);
        assert!(path.exists(), "cleanup must not unlink the replacement");
        drop(replacement);
        fs::remove_file(&path).unwrap();
        let socket = bind(&path).unwrap();
        let watcher = socket.watch().unwrap();
        assert!(watcher.valid());
        fs::rename(&root, tmp.path().join("moved")).unwrap();
        notified(&watcher);
        assert!(!watcher.valid(), "renaming the root invalidates the watch");
    }
    #[test]
    fn private_socket_permissions_identity_cleanup_and_same_uid_peer() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("http.sock");
        let bound = bind(&path).unwrap();
        assert_eq!(fs::symlink_metadata(&path).unwrap().mode() & 0o7777, 0o600);
        let client = connect(&path, Duration::from_secs(1)).unwrap();
        let (stream, _) = bound.listener.accept().unwrap();
        peer(&stream).unwrap();
        peer(&client).unwrap();
        assert_eq!(bind(&path).err().unwrap().name(), "SocketInUse");
        drop(bound);
        assert!(!path.exists());
        // The private persistent lock is reused, not replaced or unlinked.
        let bound = bind(&path).unwrap();
        drop(bound);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn runtime_pid_uses_the_live_peer_not_a_file_or_stale_socket() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("runtime.sock");
        assert_eq!(runtime_pid(&path), None);
        // Even a plausible process number at the pathname is never authority
        // to signal it. Only a connected owned socket's credentials count.
        fs::write(&path, std::process::id().to_string()).unwrap();
        assert_eq!(runtime_pid(&path), None);
        fs::remove_file(&path).unwrap();
        let bound = bind(&path).unwrap();
        fs::write(tmp.path().join("runtime.pid"), "1").unwrap();
        assert_eq!(runtime_pid(&path), Some(std::process::id() as libc::pid_t));
        let alias = tmp.path().join("alias.sock");
        symlink(&path, &alias).unwrap();
        assert_eq!(runtime_pid(&alias), None, "do not follow socket aliases");
        drop(bound);
        assert_eq!(runtime_pid(&path), None, "no cached process after removal");
        drop(UnixListener::bind(&path).unwrap());
        assert!(path.exists(), "a stale socket name remains");
        assert_eq!(runtime_pid(&path), None);
    }

    #[test]
    fn a_live_listener_without_our_lock_is_never_unlinked() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("http.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let before = fs::symlink_metadata(&path).unwrap();
        assert_eq!(bind(&path).err().unwrap().name(), "SocketInUse");
        assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), before.ino());
        drop(listener);
        let bound = bind(&path).unwrap();
        assert_eq!(fs::symlink_metadata(&path).unwrap().mode() & 0o7777, 0o600);
        drop(bound);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_full_backlog_is_retryable_without_becoming_a_stale_socket() {
        use lh_core::error::Fact;
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("full.sock");
        // Deliberately no lh lock: bind must establish liveness from the
        // socket itself, not merely refuse an already-held lock.
        let listener = UnixListener::bind(&path).unwrap();
        let before = owned(&path).unwrap();
        // SAFETY: this test owns the live listening socket; reduce its queue
        // so a bounded number of nonblocking connections fills it.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 1) }, 0);
        let mut clients = Vec::new();
        let mut full = false;
        for _ in 0..16 {
            match start(&path) {
                Ok(stream) => clients.push(stream),
                Err(error) => {
                    assert!(error.facts().contains(&Fact::Os(libc::EAGAIN)), "{error:?}");
                    full = true;
                    break;
                }
            }
        }
        assert!(
            full && !clients.is_empty(),
            "the owned backlog did not fill"
        );
        let error = connect(&path, Duration::from_secs(1)).unwrap_err();
        assert!(error.facts().contains(&Fact::Os(libc::EAGAIN)));
        assert!(crate::client::retry_startup(&error));
        assert!(
            !refused(&path).unwrap(),
            "backlog pressure is not staleness"
        );
        assert_eq!(bind(&path).err().unwrap().name(), "SocketInUse");
        let after = owned(&path).unwrap();
        assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
        listener.set_nonblocking(true).unwrap();
        for client in clients {
            let (accepted, _) = listener.accept().unwrap();
            peer(&client).unwrap();
            peer(&accepted).unwrap();
        }
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        // Discovery's next existing retry can connect once the owner drains;
        // none of the EAGAIN attempts was a pending or phantom connection.
        let client = connect(&path, Duration::from_secs(1)).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        peer(&client).unwrap();
        peer(&accepted).unwrap();
    }

    #[test]
    fn a_refused_connect_keeps_its_os_error_and_a_long_name_is_refused() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("stale.sock");
        drop(UnixListener::bind(&path).unwrap());
        let error = connect(&path, Duration::from_secs(1)).unwrap_err();
        assert!(
            error
                .facts()
                .contains(&lh_core::error::Fact::Os(libc::ECONNREFUSED))
        );
        let long = tmp.path().join("x".repeat(PATH_LIMIT));
        assert_eq!(bind(&long).err().unwrap().name(), "SocketPathLimit");
    }

    #[test]
    fn lock_files_are_refused_without_following_them() {
        let tmp = lh_testkit::tempdir();
        let private = tmp.path().join("private");
        Directory::create(&private).unwrap();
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
    fn cleanup_never_unlinks_a_replacement_at_the_same_path() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("http.sock");
        let bound = bind(&path).unwrap();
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
    fn links_and_regular_files_are_refused_without_repair() {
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
    }
}
