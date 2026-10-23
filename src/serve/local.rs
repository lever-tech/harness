//! Per-listener loopback capability. Other OS users can reach TCP, but only
//! this user's private startup file carries its random authorization secret.
use crate::{
    error::Result,
    file::{self, Directory, Open},
};
use std::{
    fmt::Write,
    fs, io,
    net::{Ipv4Addr, Ipv6Addr, TcpListener},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::MetadataExt,
    },
    path::{Path, PathBuf},
};

/// Own both resolver destinations before a browser origin is minted. No
/// SO_REUSEPORT: another process cannot share either live listener.
pub struct Bound {
    pub ipv4: TcpListener,
    pub ipv6: Option<TcpListener>,
}
impl Bound {
    pub fn bind(port: u16) -> io::Result<Self> {
        let ipv4 = bind(false, port)?;
        let port = ipv4.local_addr()?.port();
        let ipv6 = match bind(true, port) {
            Ok(listener) => Some(listener),
            // A missing loopback address is the only allowed IPv6 exception.
            // EADDRINUSE (including an IPv6 squatter) must fail closed.
            Err(error) if error.raw_os_error() == Some(libc::EADDRNOTAVAIL) => None,
            Err(error) => return Err(error),
        };
        Ok(Self { ipv4, ipv6 })
    }
}
fn bind(ipv6: bool, port: u16) -> io::Result<TcpListener> {
    let family = if ipv6 { libc::AF_INET6 } else { libc::AF_INET };
    #[cfg(target_os = "linux")]
    let flags = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = libc::SOCK_STREAM;
    // SAFETY: socket takes no pointers and returns a new descriptor.
    let fd = unsafe { libc::socket(family, flags, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: this is the sole owner of the successfully created descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: change only this owned descriptor's close-on-exec flag.
    if unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // Reuse only dead TCP connections on restart, never a live listener.
    // SO_REUSEPORT stays disabled; both exact-address LISTEN sockets exclude
    // other binders before origin creation.
    let one: libc::c_int = 1;
    // SAFETY: a live owned socket and an exactly sized integer option.
    if unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            (&one as *const libc::c_int).cast(),
            std::mem::size_of_val(&one) as libc::socklen_t,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let bound = if ipv6 {
        // SAFETY: a live owned socket and an exactly sized integer option.
        if unsafe {
            libc::setsockopt(
                fd,
                libc::IPPROTO_IPV6,
                libc::IPV6_V6ONLY,
                (&one as *const libc::c_int).cast(),
                std::mem::size_of_val(&one) as libc::socklen_t,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: sockaddr_in6 is a plain C struct with valid zero padding.
        let mut address: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
        address.sin6_family = libc::AF_INET6 as libc::sa_family_t;
        address.sin6_port = port.to_be();
        address.sin6_addr.s6_addr = Ipv6Addr::LOCALHOST.octets();
        #[cfg(target_os = "macos")]
        {
            address.sin6_len = std::mem::size_of_val(&address) as u8;
        }
        // SAFETY: a fully initialized IPv6 loopback address of its exact size.
        unsafe {
            libc::bind(
                fd,
                (&address as *const libc::sockaddr_in6).cast(),
                std::mem::size_of_val(&address) as libc::socklen_t,
            )
        }
    } else {
        // SAFETY: sockaddr_in is a plain C struct with valid zero padding.
        let mut address: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        address.sin_family = libc::AF_INET as libc::sa_family_t;
        address.sin_port = port.to_be();
        address.sin_addr.s_addr = u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets());
        #[cfg(target_os = "macos")]
        {
            address.sin_len = std::mem::size_of_val(&address) as u8;
        }
        // SAFETY: a fully initialized IPv4 loopback address of its exact size.
        unsafe {
            libc::bind(
                fd,
                (&address as *const libc::sockaddr_in).cast(),
                std::mem::size_of_val(&address) as libc::socklen_t,
            )
        }
    };
    if bound != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: listen changes only this successfully bound owned socket.
    if unsafe { libc::listen(fd, 128) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(TcpListener::from(owned))
}
/// 160 independent random bits, in one DNS-valid label; never derived from
/// the Bearer secret. Called only after both resolver endpoints are owned.
pub fn host(port: u16) -> Result<String> {
    let mut bytes = [0u8; 20];
    file::fill(&mut bytes)?;
    let mut nonce = String::with_capacity(40);
    for byte in bytes {
        write!(nonce, "{byte:02x}").expect("writing to a String cannot fail");
    }
    Ok(format!("lh-{nonce}.localhost:{port}"))
}

pub struct Capability {
    secret: String,
    digest: [u8; 32],
}
impl Capability {
    pub fn new() -> Result<Self> {
        let secret = file::random()?;
        let digest = file::sha256(secret.as_bytes());
        Ok(Self { secret, digest })
    }
    /// One exact Bearer field; callers reject duplicates through header().
    /// Compare fixed-length digests, never a secret-dependent string prefix.
    pub fn accepts(&self, authorization: Option<&str>) -> bool {
        authorization
            .and_then(|value| value.strip_prefix("Bearer "))
            .filter(|secret| {
                secret.len() == 43
                    && secret
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            })
            .is_some_and(|secret| file::sha256(secret.as_bytes()) == self.digest)
    }
    pub fn link(&self, state_root: &Path, port: u16, host: &str) -> Result<Link> {
        let root = file::absolute(state_root)?;
        file::create_dir(&root)?;
        // Refuse a linked final directory before resolving trusted aliases.
        let original = Directory::open(&root)?;
        let root = fs::canonicalize(original.path())?;
        let directory = Directory::open(&root)?;
        super::socket::safe_ancestors(&root)?;
        let name = format!("serve-127.0.0.1-{port}.html");
        // Atomic replacement is confined to an owned private regular file.
        // Never follow or replace a symlink, device, or foreign file.
        drop(file::missing(directory.file(&name, Open::Read))?);
        let entry = serde_json::to_string(&format!("http://{host}/#cap={}", self.secret))?;
        let html = include_str!("startup.html").replace("{{ENTRY}}", &entry);
        let script = html
            .split_once("<script>")
            .and_then(|(_, rest)| rest.split_once("</script>"))
            .expect("the startup file has one script")
            .0;
        let hash = crate::base64::standard(&file::sha256(script.as_bytes()));
        let html = html.replace("{{HASH}}", &hash);
        file::replace_with(&directory, &name, &[html.as_bytes()])?;
        let held = directory.file(&name, Open::Read)?;
        Ok(Link {
            directory,
            name,
            held,
        })
    }
    #[cfg(test)]
    pub fn header(&self) -> String {
        format!("Bearer {}", self.secret)
    }
}

/// Remove only this startup file, never a replacement left by another start.
/// Abrupt process death may leave a private stale link; a new start replaces
/// it atomically and its independent capability invalidates the old secret.
pub struct Link {
    directory: Directory,
    name: String,
    // Keep the inode alive even if unlinked, so a replacement cannot reuse it.
    held: fs::File,
}
impl Link {
    pub fn path(&self) -> PathBuf {
        self.directory.path().join(&self.name)
    }
}
impl Drop for Link {
    fn drop(&mut self) {
        if let Ok(owned) = self.held.metadata()
            && fs::symlink_metadata(self.path())
                .is_ok_and(|meta| (meta.dev(), meta.ino()) == (owned.dev(), owned.ino()))
        {
            let _ = self.directory.remove(&self.name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn both_loopback_families_are_exclusive_and_ipv6_is_explicitly_v6_only() {
        let bound = Bound::bind(0).unwrap();
        let port = bound.ipv4.local_addr().unwrap().port();
        assert_eq!(
            bind(false, port).err().unwrap().raw_os_error(),
            Some(libc::EADDRINUSE)
        );
        if let Some(ipv6) = &bound.ipv6 {
            assert_eq!(ipv6.local_addr().unwrap().port(), port);
            assert_eq!(
                bind(true, port).err().unwrap().raw_os_error(),
                Some(libc::EADDRINUSE)
            );
            let mut only: libc::c_int = 0;
            let mut len = std::mem::size_of_val(&only) as libc::socklen_t;
            // SAFETY: owned live socket and correctly sized writable integer.
            let result = unsafe {
                libc::getsockopt(
                    ipv6.as_raw_fd(),
                    libc::IPPROTO_IPV6,
                    libc::IPV6_V6ONLY,
                    (&mut only as *mut libc::c_int).cast(),
                    &mut len,
                )
            };
            assert_eq!(result, 0);
            assert_eq!(only, 1);
        } else {
            assert_eq!(
                bind(true, port).err().unwrap().raw_os_error(),
                Some(libc::EADDRNOTAVAIL)
            );
        }
        for listener in [Some(&bound.ipv4), bound.ipv6.as_ref()]
            .into_iter()
            .flatten()
        {
            let mut shared: libc::c_int = 1;
            let mut len = std::mem::size_of_val(&shared) as libc::socklen_t;
            // SAFETY: owned live socket and correctly sized writable integer.
            let result = unsafe {
                libc::getsockopt(
                    listener.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_REUSEPORT,
                    (&mut shared as *mut libc::c_int).cast(),
                    &mut len,
                )
            };
            assert_eq!(result, 0);
            assert_eq!(shared, 0);
        }
    }

    #[test]
    fn capabilities_are_per_start_and_only_exact_bearer_headers_work() {
        let one = Capability::new().unwrap();
        let two = Capability::new().unwrap();
        assert!(one.accepts(Some(&one.header())));
        assert!(!two.accepts(Some(&one.header())));
        for value in [
            None,
            Some(""),
            Some("Bearer wrong"),
            Some(one.secret.as_str()),
            Some("Basic ignored"),
        ] {
            assert!(!one.accepts(value));
        }
    }

    #[test]
    fn private_link_replacement_and_identity_preserving_cleanup() {
        let tmp = crate::test_support::tempdir();
        let host = "lh-fixture.localhost:8790";
        let one = Capability::new().unwrap();
        let first = one.link(tmp.path(), 8790, host).unwrap();
        let path = first.path();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o600);
        assert_eq!(fs::metadata(tmp.path()).unwrap().mode() & 0o7777, 0o700);
        let html = fs::read_to_string(&path).unwrap();
        assert!(html.contains(&format!("http://{host}/#cap={}", one.secret)));
        assert!(!html.contains("href=\""));
        let script = html
            .split_once("<script>")
            .unwrap()
            .1
            .split_once("</script>")
            .unwrap()
            .0;
        let hash = crate::base64::standard(&file::sha256(script.as_bytes()));
        assert!(html.contains(&format!("script-src 'sha256-{hash}'")));
        assert!(!path.to_string_lossy().contains(&one.secret));
        let two = Capability::new().unwrap();
        let second = two.link(tmp.path(), 8790, host).unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains(&one.secret));
        drop(first);
        assert!(path.exists());
        drop(second);
        assert!(!path.exists());
    }

    #[test]
    fn cleanup_keeps_a_symlink_replacement_and_nonprivate_roots_are_not_repaired() {
        let tmp = crate::test_support::tempdir();
        let cap = Capability::new().unwrap();
        let host = "lh-fixture.localhost:8790";
        let link = cap.link(tmp.path(), 8790, host).unwrap();
        let path = link.path();
        fs::remove_file(&path).unwrap();
        let kept = tmp.path().join("kept");
        fs::write(&kept, "unchanged").unwrap();
        symlink(&kept, &path).unwrap();
        drop(link);
        assert!(
            fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&kept).unwrap(), "unchanged");
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(cap.link(tmp.path(), 8790, host).is_err());
        assert_eq!(fs::metadata(tmp.path()).unwrap().mode() & 0o7777, 0o755);
    }

    #[test]
    fn linked_files_parents_and_unsafe_ancestors_are_refused_without_repair() {
        let tmp = crate::test_support::tempdir();
        let root = tmp.path().join("private");
        Directory::create(&root).unwrap();
        let cap = Capability::new().unwrap();
        let host = "lh-fixture.localhost:8790";
        let destination = root.join("serve-127.0.0.1-8790.html");
        let kept = tmp.path().join("kept");
        fs::write(&kept, "unchanged").unwrap();
        symlink(&kept, &destination).unwrap();
        assert!(cap.link(&root, 8790, host).is_err());
        assert!(
            fs::symlink_metadata(&destination)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&kept).unwrap(), "unchanged");
        fs::remove_file(destination).unwrap();
        let alias = tmp.path().join("linked");
        symlink(&root, &alias).unwrap();
        assert!(cap.link(&alias, 8790, host).is_err());
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o777)).unwrap();
        assert!(cap.link(&root, 8790, host).is_err());
        assert_eq!(fs::metadata(tmp.path()).unwrap().mode() & 0o7777, 0o777);
        assert!(!root.join("serve-127.0.0.1-8790.html").exists());
    }
}
