//! Descriptor-relative traversal: no check-then-open path operations.
use crate::{ENTRIES, Error, Result};
use std::{
    ffi::{CStr, CString, OsStr, OsString},
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::MetadataExt,
        },
    },
    path::{Component, Path, PathBuf},
};

#[derive(Debug)]
pub struct Dir(File);
fn open_at(dir: &File, name: &OsStr, flags: i32, mode: u32) -> io::Result<File> {
    let name = CString::new(name.as_bytes()).map_err(|_| io::ErrorKind::InvalidInput)?;
    // SAFETY: dir is live, name is NUL terminated, flags/mode are openat values.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}
pub fn absolute(path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(Error::new("InvalidPath"));
    }
    if path.as_os_str().len() > 4096 {
        return Err(Error::new("PathLimit"));
    }
    if path.is_absolute() {
        Ok(path.to_owned())
    } else {
        Ok(std::env::current_dir()
            .map_err(|_| Error::new("CurrentDirectory"))?
            .join(path))
    }
}
impl Dir {
    pub fn identity(&self) -> Result<(u64, u64)> {
        let m = self
            .0
            .metadata()
            .map_err(|_| Error::new("DirectoryMetadata"))?;
        Ok((m.dev(), m.ino()))
    }
    pub fn open(path: &Path) -> Result<Self> {
        let path = absolute(path)?;
        let mut dir = Self(File::open("/").map_err(|_| Error::new("DirectoryOpen"))?);
        let mut count = 0;
        for component in path.components() {
            let name = match component {
                Component::RootDir | Component::CurDir => continue,
                Component::Normal(name) => name,
                Component::ParentDir => OsStr::new(".."),
                Component::Prefix(_) => return Err(Error::new("InvalidPath")),
            };
            count += 1;
            if count > 256 {
                return Err(Error::new("PathLimit"));
            }
            dir = dir.child(name).map_err(|_| Error::new("DirectoryOpen"))?;
        }
        Ok(dir)
    }
    pub fn child(&self, name: &OsStr) -> io::Result<Self> {
        plain(name)?;
        open_at(&self.0, name, libc::O_RDONLY | libc::O_DIRECTORY, 0).map(Self)
    }
    pub fn file(&self, name: &OsStr) -> io::Result<File> {
        plain(name)?;
        let file = open_at(&self.0, name, libc::O_RDONLY, 0)?;
        if lh_host::file::check(&file, false).is_err() {
            let m = file.metadata()?;
            // A read-only private copy is valid too; never relax links/owner.
            // SAFETY: geteuid has no preconditions.
            let uid = unsafe { libc::geteuid() };
            if !m.is_file() || m.nlink() != 1 || m.mode() & 0o7777 != 0o400 || m.uid() != uid {
                return Err(io::ErrorKind::InvalidInput.into());
            }
        }
        Ok(file)
    }
    pub fn entries(&self, remaining: &mut usize) -> Result<Vec<OsString>> {
        // An independent open gives each enumeration its own directory offset.
        let file = open_at(
            &self.0,
            OsStr::new("."),
            libc::O_RDONLY | libc::O_DIRECTORY,
            0,
        )
        .map_err(|_| Error::new("DirectoryRead"))?;
        use std::os::fd::IntoRawFd;
        let fd = file.into_raw_fd();
        // SAFETY: fd is owned and is a directory; success transfers ownership.
        let stream = unsafe { libc::fdopendir(fd) };
        if stream.is_null() {
            // SAFETY: fdopendir failed, so fd is still ours.
            unsafe {
                libc::close(fd);
            }
            return Err(Error::new("DirectoryRead"));
        }
        struct Stream(*mut libc::DIR);
        impl Drop for Stream {
            fn drop(&mut self) {
                // SAFETY: this guard uniquely owns the live stream.
                unsafe {
                    libc::closedir(self.0);
                }
            }
        }
        let stream = Stream(stream);
        let mut entries = Vec::new();
        loop {
            // SAFETY: the platform errno pointer is valid on this thread.
            unsafe {
                *errno() = 0;
            }
            // SAFETY: stream is live; returned memory is consumed before readdir.
            let entry = unsafe { libc::readdir(stream.0) };
            if entry.is_null() {
                // SAFETY: errno remains valid on this thread.
                if unsafe { *errno() } != 0 {
                    return Err(Error::new("DirectoryRead"));
                }
                break;
            }
            // SAFETY: readdir supplied a NUL-terminated d_name in a live entry.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            if *remaining == 0 {
                return Err(Error::new("DirectoryLimit"));
            }
            *remaining -= 1;
            entries.push(OsString::from_vec(name.to_vec()));
        }
        entries.sort();
        Ok(entries)
    }
    pub fn create_child(&self, name: &OsStr) -> Result<Self> {
        plain(name).map_err(|_| Error::new("InvalidOutput"))?;
        let name_c = CString::new(name.as_bytes()).map_err(|_| Error::new("InvalidOutput"))?;
        // SAFETY: parent is live, name_c is NUL terminated; 0700 is private.
        if unsafe { libc::mkdirat(self.0.as_raw_fd(), name_c.as_ptr(), 0o700) } != 0 {
            return Err(Error::new("OutputExistsOrUnavailable"));
        }
        let dir = self.child(name).map_err(|_| Error::new("OutputOpen"))?;
        let meta = dir.0.metadata().map_err(|_| Error::new("OutputMetadata"))?;
        // Refuse an unexpectedly permissive/replaced output directory.
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        if meta.mode() & 0o077 != 0 || meta.uid() != uid {
            return Err(Error::new("OutputNotPrivate"));
        }
        Ok(dir)
    }
    /// Check held-directory ancestry, not mutable pathname prefixes.
    pub fn outside(&self, sessions: &[Self]) -> Result<()> {
        let identity = Self::identity;
        let roots = sessions
            .iter()
            .map(identity)
            .collect::<Result<std::collections::BTreeSet<_>>>()?;
        let mut current = self
            .child(OsStr::new("."))
            .map_err(|_| Error::new("DirectoryOpen"))?;
        for _ in 0..256 {
            let here = identity(&current)?;
            if roots.contains(&here) {
                return Err(Error::new("OutputInsideSession"));
            }
            let parent = current
                .child(OsStr::new(".."))
                .map_err(|_| Error::new("DirectoryOpen"))?;
            if identity(&parent)? == here {
                return Ok(());
            }
            current = parent;
        }
        Err(Error::new("PathLimit"))
    }
    pub fn write(&self, name: &str, bytes: &[u8]) -> Result<()> {
        let mut file = open_at(
            &self.0,
            OsStr::new(name),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )
        .map_err(|_| Error::new("OutputCreate"))?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|_| Error::new("OutputWrite"))
    }
}
fn plain(name: &OsStr) -> io::Result<()> {
    if name.is_empty() || name.as_bytes().contains(&b'/') || name.as_bytes().contains(&0) {
        Err(io::ErrorKind::InvalidInput.into())
    } else {
        Ok(())
    }
}
#[cfg(target_os = "macos")]
unsafe fn errno() -> *mut libc::c_int {
    // SAFETY: libc returns the current thread's errno location.
    unsafe { libc::__error() }
}
#[cfg(not(target_os = "macos"))]
unsafe fn errno() -> *mut libc::c_int {
    // SAFETY: libc returns the current thread's errno location (Linux).
    unsafe { libc::__errno_location() }
}
pub fn open_source(path: &Path) -> Result<(Dir, File)> {
    let path = absolute(path)?;
    let dir = Dir::open(path.parent().ok_or(Error::new("InvalidPath"))?)?;
    let file = dir
        .file(path.file_name().ok_or(Error::new("InvalidPath"))?)
        .map_err(|_| Error::new("FileOpen"))?;
    Ok((dir, file))
}
pub fn open_file(path: &Path) -> Result<File> {
    open_source(path).map(|(_, file)| file)
}
pub fn read(file: &mut File, bytes: usize) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    file.take(bytes as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|_| Error::new("FileRead"))?;
    if data.len() > bytes {
        return Err(Error::new("FileLimit"));
    }
    Ok(data)
}
pub fn state_root(state: Option<PathBuf>, home: Option<PathBuf>) -> Result<PathBuf> {
    state
        .filter(|p| p.is_absolute())
        .or_else(|| {
            home.filter(|p| p.is_absolute())
                .map(|p| p.join(".local/state"))
        })
        .map(|p| p.join("lh/sessions"))
        .ok_or(Error::new("StatePathUnavailable"))
}
pub use lh_host::session::id::valid_id;
pub fn find(root: &Path, id: &str, lookup: &mut Lookup) -> Result<PathBuf> {
    if !valid_id(id) {
        return Err(Error::new("InvalidId"));
    }
    let mut path = absolute(root)?;
    let mut dir = Dir::open(&path)?;
    for (i, part) in id.split('/').enumerate() {
        if i > 0 {
            dir = dir
                .child(OsStr::new("agents"))
                .map_err(|_| Error::new("SessionNotFound"))?;
            path.push("agents");
        }
        let fold = part
            .chars()
            .map(|c| match c.to_ascii_lowercase() {
                'i' | 'l' => '1',
                'o' => '0',
                c => c,
            })
            .collect::<String>();
        let entries = lookup.list(&dir)?;
        let name = entries
            .iter()
            .find(|n| n.as_os_str() == OsStr::new(part))
            .or_else(|| {
                (i == 0)
                    .then(|| entries.iter().find(|n| n.as_os_str() == OsStr::new(&fold)))
                    .flatten()
            })
            .ok_or(Error::new("SessionNotFound"))?;
        dir = dir.child(name).map_err(|_| Error::new("SessionNotFound"))?;
        path.push(name);
    }
    Ok(path)
}
pub fn resolve(root: &Path, input: &str, lookup: &mut Lookup) -> Result<PathBuf> {
    if input.starts_with('/') || input.starts_with("./") || input.starts_with("../") {
        let path = absolute(Path::new(input))?;
        let path = if path.file_name() == Some(OsStr::new("conversation.jsonl")) {
            path.parent().ok_or(Error::new("InvalidPath"))?.to_owned()
        } else {
            path
        };
        Dir::open(&path)?;
        Ok(path)
    } else {
        if root.as_os_str().is_empty() {
            return Err(Error::new("StatePathUnavailable"));
        }
        find(root, input, lookup)
    }
}
/// Cache one bounded enumeration per physical directory for the entire batch.
pub struct Lookup {
    remaining: usize,
    names: std::collections::BTreeMap<(u64, u64), Vec<OsString>>,
}
impl Lookup {
    pub fn list(&mut self, dir: &Dir) -> Result<&[OsString]> {
        let m = dir
            .0
            .metadata()
            .map_err(|_| Error::new("DirectoryMetadata"))?;
        let names = match self.names.entry((m.dev(), m.ino())) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(dir.entries(&mut self.remaining)?)
            }
        };
        Ok(names)
    }
}
pub fn budget() -> Lookup {
    Lookup {
        remaining: ENTRIES,
        names: std::collections::BTreeMap::new(),
    }
}
