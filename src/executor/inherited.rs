//! Startup-only protection of descriptors supplied by the parent process.
use std::{ffi::OsString, fs, io, os::unix::ffi::OsStrExt};

const MAX_ENTRIES: usize = 1_048_576;

/// Mark inherited descriptors >= 3 close-on-exec, without closing them or
/// changing descriptors 0-2. Call first in `main`, before opening resources
/// or starting threads. This is descriptor hygiene, not a sandbox.
pub fn protect_inherited_fds() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        linux_startup(close_range, || mark_directory("/proc/self/fd"))
    }
    #[cfg(target_os = "macos")]
    {
        mark_directory("/dev/fd")
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "inherited descriptor protection requires Linux or macOS",
        ))
    }
}

#[cfg(target_os = "linux")]
fn close_range() -> io::Result<()> {
    // CLOSE_RANGE_CLOEXEC marks descriptors; unlike flags=0, it closes none.
    // SAFETY: close_range takes integer arguments and no pointers. The range
    // excludes stdio, and CLOEXEC changes only descriptor flags.
    let result = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3u32,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    };
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(target_os = "linux")]
fn linux_startup(
    fast: impl FnOnce() -> io::Result<()>,
    fallback: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    match fast() {
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOSYS | libc::EINVAL | libc::EPERM)
            ) =>
        {
            fallback()
        }
        result => result,
    }
}

fn mark_directory(path: &str) -> io::Result<()> {
    let fds = {
        let directory = fs::read_dir(path)?;
        collect_fds(directory.map(|entry| entry.map(|entry| entry.file_name())))?
    };
    // The iterator (and its descriptor) is gone before any flags are changed.
    for fd in fds {
        if fd >= 3 {
            mark_fd(fd)?;
        }
    }
    Ok(())
}

fn collect_fds(
    entries: impl IntoIterator<Item = io::Result<OsString>>,
) -> io::Result<Vec<libc::c_int>> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid descriptor directory entry",
        )
    };
    let mut fds = Vec::new();
    for (index, entry) in entries.into_iter().enumerate() {
        if index >= MAX_ENTRIES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "too many descriptor directory entries",
            ));
        }
        let name = entry?;
        let bytes = name.as_bytes();
        if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
            return Err(invalid());
        }
        let mut fd: libc::c_int = 0;
        for byte in bytes {
            fd = fd
                .checked_mul(10)
                .and_then(|fd| fd.checked_add((byte - b'0').into()))
                .ok_or_else(invalid)?;
        }
        fds.push(fd);
    }
    Ok(fds)
}

fn mark_fd(fd: libc::c_int) -> io::Result<()> {
    // SAFETY: F_GETFD takes only a descriptor and does not access memory.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    let result = if flags == -1 {
        -1
    } else {
        // SAFETY: F_SETFD takes integer flags; preserve the existing ones.
        unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) }
    };
    if result == -1 {
        let error = io::Error::last_os_error();
        // Enumeration includes its now-closed directory descriptor. A
        // descriptor that disappeared before marking is harmless too.
        if error.raw_os_error() != Some(libc::EBADF) {
            return Err(error);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::{fd::AsRawFd, unix::ffi::OsStringExt};

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_fallback_is_only_for_the_three_accepted_errors() {
        for errno in [libc::ENOSYS, libc::EINVAL, libc::EPERM] {
            let mut called = false;
            linux_startup(
                || Err(io::Error::from_raw_os_error(errno)),
                || {
                    called = true;
                    Ok(())
                },
            )
            .unwrap();
            assert!(called, "errno {errno}");
        }
        linux_startup(|| Ok(()), || panic!("fallback after success")).unwrap();
        for errno in [
            libc::EIO,
            libc::EBADF,
            libc::ENOMEM,
            libc::EACCES,
            libc::EINTR,
        ] {
            let error = linux_startup(
                || Err(io::Error::from_raw_os_error(errno)),
                || panic!("unexpected fallback for {errno}"),
            )
            .unwrap_err();
            assert_eq!(error.raw_os_error(), Some(errno));
        }
        let error = linux_startup(
            || Err(io::Error::from_raw_os_error(libc::ENOSYS)),
            || Err(io::Error::from_raw_os_error(libc::EIO)),
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
    }

    #[test]
    fn descriptor_names_are_strict_ascii_decimal_that_fits_c_int() {
        let largest = libc::c_int::MAX.to_string();
        let fds = collect_fds(["0", "2", "003", &largest].map(|name| Ok(name.into()))).unwrap();
        assert_eq!(fds, [0, 2, 3, libc::c_int::MAX]);
        for bytes in [
            &b""[..],
            b"-1",
            b"+3",
            b" 3",
            b"3\n",
            b"3x",
            b".",
            b"..",
            b"\xff",
            "３".as_bytes(),
            b"2147483648",
            b"99999999999999999999999999999999",
        ] {
            let entry = OsString::from_vec(bytes.to_vec());
            let error = collect_fds([Ok(entry)]).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{bytes:?}");
        }
    }

    #[test]
    fn descriptor_listing_is_bounded_and_propagates_errors() {
        let entries = || std::iter::repeat_with(|| Ok(OsString::from("3")));
        assert_eq!(
            collect_fds(entries().take(MAX_ENTRIES - 1)).unwrap().len(),
            MAX_ENTRIES - 1
        );
        assert_eq!(
            collect_fds(entries().take(MAX_ENTRIES)).unwrap().len(),
            MAX_ENTRIES
        );
        assert_eq!(
            collect_fds(entries().take(MAX_ENTRIES + 1))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let error = collect_fds([
            Ok(OsString::from("3")),
            Err(io::Error::from_raw_os_error(libc::EIO)),
        ])
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
        assert!(collect_fds(std::iter::empty()).unwrap().is_empty());
    }

    #[test]
    fn marking_keeps_a_descriptor_open_and_ignores_ebadf() {
        let file = fs::File::open("/dev/null").unwrap();
        // SAFETY: this test owns the descriptor; only its CLOEXEC flag changes.
        let cleared = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) };
        assert_eq!(cleared, 0);
        mark_fd(file.as_raw_fd()).unwrap();
        // SAFETY: F_GETFD reads only the flags of this owned descriptor.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
        assert_ne!(flags, -1);
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
        mark_fd(-1).unwrap();
    }
}
