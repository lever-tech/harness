//! Small Unix file primitives. Auth and session stores retain distinct guarantees.
use crate::error::{Error, Result};
use std::{
    ffi::CString,
    fs::{self, File, OpenOptions},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::Path,
};

pub struct Directory(File);
impl Directory {
    pub fn create(path: &Path) -> Result<Self> {
        fs::DirBuilder::new().mode(0o700).create(path)?;
        Self::open(path)
    }
    pub fn open(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(path)?;
        check(&file, true)?;
        Ok(Self(file))
    }
    pub fn file(&self, name: &str, create: bool, writable: bool) -> Result<File> {
        let name = name_c(name)?;
        let flags = libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | if writable {
                libc::O_RDWR
            } else {
                libc::O_RDONLY
            }
            | if create {
                libc::O_CREAT | libc::O_EXCL
            } else {
                0
            };
        // SAFETY: owned directory descriptor, validated NUL-terminated single component.
        let fd = unsafe {
            libc::openat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                flags,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: openat returned a new owned descriptor.
        let file = unsafe { File::from_raw_fd(fd) };
        check(&file, false)?;
        Ok(file)
    }
    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        let from = name_c(from)?;
        let to = name_c(to)?;
        // SAFETY: both names are validated and relative to the held directory.
        if unsafe {
            libc::renameat(
                self.0.as_raw_fd(),
                from.as_ptr(),
                self.0.as_raw_fd(),
                to.as_ptr(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }
    pub fn remove(&self, name: &str) -> Result<()> {
        let name = name_c(name)?;
        // SAFETY: one validated component, held descriptor, no directory removal.
        if unsafe { libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }
    pub fn sync(&self) -> Result<()> {
        self.0.sync_all()?;
        Ok(())
    }
}
fn name_c(name: &str) -> Result<CString> {
    if name.is_empty() || matches!(name, "." | "..") || name.contains('/') {
        return Err(Error::new("InvalidPath"));
    }
    CString::new(name).map_err(|_| Error::new("InvalidPath"))
}
pub fn check(file: &File, directory: bool) -> Result<()> {
    let meta = file.metadata()?;
    // SAFETY: geteuid has no parameters or memory side effects.
    let uid = unsafe { libc::geteuid() };
    let expected = if directory { 0o700 } else { 0o600 };
    if meta.uid() != uid
        || meta.mode() & 0o7777 != expected
        || (directory && !meta.is_dir())
        || (!directory && (!meta.is_file() || meta.nlink() != 1))
    {
        return Err(Error::new("UnsafePermissions"));
    }
    Ok(())
}
pub fn lock(file: &File, exclusive: bool) -> Result<bool> {
    // SAFETY: flock operates on the borrowed valid descriptor only.
    if unsafe {
        libc::flock(
            file.as_raw_fd(),
            if exclusive {
                libc::LOCK_EX | libc::LOCK_NB
            } else {
                libc::LOCK_SH | libc::LOCK_NB
            },
        )
    } == 0
    {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::WouldBlock {
        Ok(false)
    } else {
        Err(error.into())
    }
}
