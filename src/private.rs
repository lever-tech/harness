//! Small Unix file primitives. Auth and session stores retain distinct guarantees.
use crate::{
    cancel::{self, Flag},
    error::{Error, Result},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::{
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::Path,
    time::{Duration, Instant},
};

/// A private directory of whole-file records, held under an exclusive lock.
/// Each write replaces its file atomically; one cooperating writer at a time.
pub struct Store {
    dir: Directory,
    _lock: File,
}
impl Store {
    pub fn open(path: &Path, create: bool, flag: &Flag) -> Result<Self> {
        cancel::check(flag)?;
        if create {
            let parent = path.parent().ok_or(Error::new("InvalidPath"))?;
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
            match fs::DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        let dir = Directory::open(path)?;
        let held = match dir.file("lock", create, true) {
            Ok(file) => file,
            Err(e) if create && e.name() == "PathAlreadyExists" => dir.file("lock", false, true)?,
            Err(e) => return Err(e),
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while !lock(&held, true)? {
            if Instant::now() >= deadline {
                return Err(Error::new("StoreBusy"));
            }
            cancel::sleep(flag, Duration::from_millis(5))?;
        }
        cancel::check(flag)?;
        Ok(Self { dir, _lock: held })
    }
    /// The file's bytes, or `None` if it does not exist.
    pub fn read(&self, name: &str, limit: usize) -> Result<Option<Vec<u8>>> {
        let file = match self.dir.file(name, false, false) {
            Ok(file) => file,
            Err(e) if e.name() == "FileNotFound" => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut bytes = Vec::new();
        file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
        if bytes.len() > limit {
            return Err(Error::new("CredentialLimit"));
        }
        Ok(Some(bytes))
    }
    pub fn write(&self, name: &str, bytes: &[u8]) -> Result<()> {
        let temporary = format!("{name}-{}.tmp", random()?);
        let mut file = self.dir.file(&temporary, true, true)?;
        let result: Result<()> = (|| {
            file.write_all(bytes)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            self.dir.rename(&temporary, name)?;
            self.dir.sync()
        })();
        let _ = self.dir.remove(&temporary);
        result
    }
}
pub fn random() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| Error::new("RandomFailed"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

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
