//! Unix file primitives: bounded reads, paths, and private files that never
//! follow links. Auth and session stores keep distinct guarantees.
use crate::{
    cancel::{self, Flag},
    clock::Clock,
    error::PathLabel,
};
use lh_core::base64;
use lh_core::error::{Error, Fact, Result};
use std::{
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, Read, Write},
    ops::Deref,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::Duration,
};

/// A private directory of whole-file records, held under an exclusive lock.
/// Each write replaces its file atomically; one cooperating writer at a time.
pub struct Store {
    dir: Directory,
    _lock: Locked,
}
impl Store {
    /// Waits for the lock while `flag` allows, up to a minute: longer than a
    /// token refresh holds it.
    pub fn open(path: &Path, create: bool, flag: &Flag, clock: &Clock) -> Result<Self> {
        cancel::check(flag)?;
        let (dir, mut held) = Self::prepare(path, create)?;
        let deadline = clock.now() + Duration::from_secs(60);
        let lock = loop {
            match Locked::take(held)? {
                Ok(lock) => break lock,
                Err(file) => held = file,
            }

            if clock.now() >= deadline {
                return Err(Error::new("StoreBusy").path(path));
            }
            #[cfg(test)]
            store_wait::waiting(path);
            cancel::check(flag)?;
            std::thread::sleep(Duration::from_millis(5));
        };

        cancel::check(flag)?;
        Ok(Self { dir, _lock: lock })
    }
    /// The store's private directory, made if `create`, and its lock file,
    /// opened for writing but not locked: what a write needs, checked before
    /// a long wait such as a login the user must approve.
    pub fn prepare(path: &Path, create: bool) -> Result<(Directory, File)> {
        if create {
            create_dir(path)?;
        }
        let dir = Directory::open(path)?;
        let lock = dir.file("lock", if create { Open::Either } else { Open::Write })?;
        Ok((dir, lock))
    }
    pub fn read(&self, name: &str, limit: usize) -> Result<Option<Vec<u8>>> {
        let Some(file) = missing(self.dir.file(name, Open::Read))? else {
            return Ok(None);
        };
        read_all(file, limit).map(Some)
    }
    pub fn write(&self, name: &str, bytes: &[u8]) -> Result<()> {
        replace(&self.dir, name, bytes)
    }
}
/// Replace `name` inside `dir` with `bytes` and a newline, atomically.
pub fn replace(dir: &Directory, name: &str, bytes: &[u8]) -> Result<()> {
    replace_with(dir, name, &[bytes, b"\n"])
}
/// Replace `name` inside `dir` with `parts`, atomically: a temporary file is
/// written and synced, then renamed over the old one.
pub fn replace_with(dir: &Directory, name: &str, parts: &[&[u8]]) -> Result<()> {
    let temporary = format!("{name}-{}.tmp", random()?);
    let mut file = dir.file(&temporary, Open::New)?;
    let result: Result<()> = (|| {
        parts.iter().try_for_each(|part| file.write_all(part))?;
        file.sync_all()?;
        dir.rename(&temporary, name)?;
        dir.sync()
    })();
    let _ = dir.remove(&temporary);
    result
}
/// A private directory and any missing parents.
pub fn create_dir(path: &Path) -> Result<()> {
    let created = fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path);
    created.map_err(|error| Error::from(error).path(path))
}
/// Moves the directory `from` to `to`, where nothing is: a move never
/// takes the place of what is there. Fails naming the one that is in the way,
/// or `from`.
pub fn move_dir(from: &Path, to: &Path) -> Result<()> {
    if fs::symlink_metadata(to).is_ok() {
        return Err(Error::new("AlreadyThere").path(to));
    }
    fs::rename(from, to).map_err(|error| Error::from(error).path(from))
}
/// Whether `path` exists as a file of its own: a symlink or a directory in
/// its place is not one. Only a missing path says no; any other failure to
/// look is an error, never "no".
pub fn marked(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(found) => Ok(found.is_file()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Error::from(error).path(path)),
    }
}
/// Makes the empty file `path`, unless it is there already.
pub fn mark(path: &Path) -> Result<()> {
    match create_file(path, b"") {
        Err(error) if error.name() == Error::PATH_ALREADY_EXISTS => Ok(()),
        made => made,
    }
}
/// Removes the file `path`, unless it is not there.
pub fn unmark(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed.map_err(|error| Error::from(error).path(path)),
    }
}
/// A new private file holding `bytes`. Never replaces an existing one.
pub fn create_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let create = || -> Result<()> {
        let mut options = OpenOptions::new();
        let mut file = options
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        Ok(file.write_all(bytes)?)
    };
    create().map_err(|error| error.path(path))
}
/// 32 random bytes as URL-safe base64: a name no one can guess.
pub fn random() -> Result<String> {
    let mut bytes = [0u8; 32];
    fill(&mut bytes)?;
    Ok(base64::encode(&bytes))
}
/// `bytes` from the system's secure random source.
pub fn fill(bytes: &mut [u8]) -> Result<()> {
    use ring::rand::SecureRandom;
    (ring::rand::SystemRandom::new().fill(bytes)).map_err(|_| Error::new("RandomFailed"))
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    digest.as_ref().try_into().expect("a 32-byte digest")
}

/// The SHA-256 of everything `reader` yields, read in bounded chunks: the
/// digest of a file too large to hold, such as this executable.
pub(crate) fn sha256_reader(mut reader: impl Read) -> Result<[u8; 32]> {
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    let mut chunk = [0u8; 64 * 1024];
    loop {
        match reader.read(&mut chunk)? {
            0 => break,
            read => context.update(&chunk[..read]),
        }
    }
    let digest = context.finish();
    Ok(digest.as_ref().try_into().expect("a 32-byte digest"))
}

pub fn missing<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Err(error) if error.name() == Error::FILE_NOT_FOUND => Ok(None),
        result => result.map(Some),
    }
}
/// The bytes up to and including the next line end, reading at most `limit`:
/// empty at the end of input, and without the end when the input ended
/// first or the line is longer. The one line reader of HTTP heads, SSE, and
/// session logs.
pub fn line(reader: &mut impl BufRead, limit: usize) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    reader.take(limit as u64).read_until(b'\n', &mut line)?;
    Ok(line)
}
/// All of `reader`, failing with `InputLimit` past `limit` bytes.
pub fn read_all(reader: impl Read, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(Error::new("InputLimit"));
    }
    Ok(bytes)
}
/// A regular UTF-8 file of at most `limit` bytes. Unlike `Directory`, it may be
/// any user's file: config, policy, prompt, CA bundle.
pub fn read(path: &Path, limit: usize) -> Result<String> {
    let bytes = read_bytes(path, limit)?;
    String::from_utf8(bytes).map_err(|_| Error::new("InvalidUtf8").path(path))
}
/// A regular file of at most `limit` bytes, such as an image the user adds.
pub(crate) fn read_bytes(path: &Path, limit: usize) -> Result<Vec<u8>> {
    read_all(regular(path)?, limit).map_err(|error| error.path(path))
}
/// A regular file, opened to read: never a FIFO or a device, which could
/// block the open or never end.
pub fn regular(path: &Path) -> Result<File> {
    let open = || -> Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(Error::new("NotRegularFile"));
        }
        Ok(file)
    };
    open().map_err(|error| error.path(path))
}

/// The regular file `path` names under the directory `root`, opened to read.
/// Links are followed, the root's own too, but none out of it: a directory
/// that is shown gives what is in it, not what something in it points at.
pub fn within(root: &Path, path: &Path) -> Result<File> {
    regular(&inside(root, path)?)
}

/// Where `path` under the directory `root` leads, which is in `root`.
fn inside(root: &Path, path: &Path) -> Result<PathBuf> {
    let real = |path: &Path| fs::canonicalize(path).map_err(|error| Error::from(error).path(path));

    let named = root.join(path);
    let root = real(root)?;
    let found = real(&named)?;

    if !found.starts_with(&root) {
        let directory = Fact::Detail("directory", crate::error::home(&root));

        return Err(Error::new("PathEscapes").with(directory).path(&named));
    }

    Ok(found)
}

/// The most entries a directory's list names.
const LISTED: usize = 1024;

/// The list of the directory `path` names under `root`, when it names one:
/// a line an entry, by name, a directory's name ending in `/` and a file's
/// followed by its size. Links as for `within`.
pub fn listing(root: &Path, path: &Path) -> Result<Option<String>> {
    let directory = inside(root, path)?;
    let failed = |error: std::io::Error| Error::from(error).path(&directory);

    if !fs::metadata(&directory).map_err(failed)?.is_dir() {
        return Ok(None);
    }

    let mut rows = Vec::new();

    for entry in fs::read_dir(&directory).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };

        rows.push(match fs::metadata(entry.path()) {
            Ok(found) if found.is_dir() => format!("{name}/"),
            Ok(found) if found.len() == 1 => format!("{name}  1 byte"),
            Ok(found) => format!("{name}  {} bytes", found.len()),
            Err(_) => name,
        });
    }
    rows.sort();

    let more = rows.len().saturating_sub(LISTED);
    rows.truncate(LISTED);

    if more > 0 {
        rows.push(format!("({more} more are not listed)"));
    }

    Ok(Some(rows.join("\n") + "\n"))
}

/// `Ok` for an existing directory; else `InvalidDirectory`, naming the path
/// and the system's reason.
#[track_caller]
pub fn directory(path: &Path) -> Result<()> {
    let os = match fs::metadata(path) {
        Ok(meta) if meta.is_dir() => return Ok(()),
        Ok(_) => libc::ENOTDIR,
        Err(error) => error.raw_os_error().unwrap_or(libc::ENOTDIR),
    };
    Err(Error::new("InvalidDirectory").with(Fact::Os(os)).path(path))
}
pub fn absolute(path: &Path) -> Result<PathBuf> {
    lh_config::path::resolve(&std::env::current_dir()?, path)
}

/// How `Directory::file` opens a name.
pub enum Open {
    Read,
    Write,
    /// Create; fail if it exists.
    New,
    /// Open, or create if missing.
    Either,
}

/// A held directory. Its path is kept only to name it in an error.
pub struct Directory {
    file: File,
    path: PathBuf,
}
impl Directory {
    pub fn create(path: &Path) -> Result<Self> {
        let created = fs::DirBuilder::new().mode(0o700).create(path);
        created.map_err(|error| Error::from(error).path(path))?;
        Self::open(path)
    }
    pub fn open(path: &Path) -> Result<Self> {
        let open = || -> Result<File> {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
                .open(path)?;
            check(&file, true)?;
            Ok(file)
        };
        let file = open().map_err(|error| error.path(path))?;
        Ok(Self {
            file,
            path: path.to_owned(),
        })
    }
    pub(crate) fn identity(&self) -> Result<(u64, u64)> {
        let meta = self.file.metadata()?;
        Ok((meta.dev(), meta.ino()))
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn try_clone(&self) -> Result<Self> {
        let file = self
            .file
            .try_clone()
            .map_err(|error| Error::from(error).path(&self.path))?;
        Ok(Self {
            file,
            path: self.path.clone(),
        })
    }
    fn named(&self, name: &str, error: Error) -> Error {
        error.path(self.path.join(name))
    }
    pub fn file(&self, name: &str, open: Open) -> Result<File> {
        self.open_file(name, open)
            .map_err(|error| self.named(name, error))
    }
    fn open_file(&self, name: &str, open: Open) -> Result<File> {
        let name = name_c(name)?;
        let flags = libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | match open {
                Open::Read => libc::O_RDONLY,
                Open::Write => libc::O_RDWR,
                Open::New => libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                // `check` still rejects a file someone else made or linked.
                Open::Either => libc::O_RDWR | libc::O_CREAT,
            };
        // SAFETY: owned directory descriptor, validated NUL-terminated single component.
        let fd = unsafe {
            libc::openat(
                self.file.as_raw_fd(),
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
    /// Fails naming `to`: the record a failed rename leaves stale.
    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        let rename = || -> Result<()> {
            let (from, to) = (name_c(from)?, name_c(to)?);
            // SAFETY: both names are validated and relative to the held directory.
            if unsafe {
                libc::renameat(
                    self.file.as_raw_fd(),
                    from.as_ptr(),
                    self.file.as_raw_fd(),
                    to.as_ptr(),
                )
            } != 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(())
        };
        rename().map_err(|error| self.named(to, error))
    }
    pub fn remove(&self, name: &str) -> Result<()> {
        self.unlink(name, 0)
    }
    fn unlink(&self, name: &str, flags: libc::c_int) -> Result<()> {
        let remove = || -> Result<()> {
            let name = name_c(name)?;
            // SAFETY: one validated component, held descriptor, and `flags` never follows it.
            if unsafe { libc::unlinkat(self.file.as_raw_fd(), name.as_ptr(), flags) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(())
        };
        remove().map_err(|error| self.named(name, error))
    }
    /// Clones the already-verified regular file `source` into this directory
    /// under `name` using APFS copy-on-write, preserving mode and never
    /// overwriting an existing entry.
    #[cfg(target_os = "macos")]
    pub(crate) fn clone_from(&self, source: &File, name: &str) -> io::Result<()> {
        let name = name_c(name).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        // From `<sys/clonefile.h>` (`CLONE_NOFOLLOW`).
        const CLONE_NOFOLLOW: u32 = 0x0001;
        // SAFETY: `source` and `self.file` are live owned descriptors, and
        // `name` is a validated NUL-terminated single path component.
        let cloned = unsafe {
            libc::fclonefileat(
                source.as_raw_fd(),
                self.file.as_raw_fd(),
                name.as_ptr(),
                CLONE_NOFOLLOW,
            )
        };
        if cloned != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    pub fn sync(&self) -> Result<()> {
        sync(&self.file).map_err(|error| Error::from(error).path(&self.path))
    }
    /// The names this directory holds, one component each. A name that is not
    /// UTF-8 is left out: this program writes no such name.
    pub fn entries(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&self.path).map_err(|e| Error::from(e).path(&self.path))? {
            let entry = entry.map_err(|e| Error::from(e).path(&self.path))?;
            if let Some(name) = entry.file_name().to_str() {
                names.push(name.to_owned());
            }
        }
        Ok(names)
    }
}
/// Makes what `file` holds durable, a session log or a directory's entries:
/// the one durability primitive per platform, `fdatasync(2)` on Linux and
/// `fsync(2)` on macOS. On macOS that orders the data against a kernel
/// crash, not against power loss: the drive-cache flush (`F_FULLFSYNC`)
/// that std's `sync_all`/`sync_data` ask for queues behind every writer on
/// the device.
pub fn sync(file: &File) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    // SAFETY: a held descriptor; fdatasync reads no memory of ours.
    let synced = unsafe { libc::fdatasync(file.as_raw_fd()) };
    #[cfg(not(target_os = "linux"))]
    // SAFETY: a held descriptor; fsync reads no memory of ours.
    let synced = unsafe { libc::fsync(file.as_raw_fd()) };
    if synced != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
/// Makes the entries of the directory at `path` durable; it may be any
/// directory the user names, private or not.
pub(crate) fn sync_directory(path: &Path) -> Result<()> {
    (File::open(path).and_then(|dir| sync(&dir))).map_err(|error| Error::from(error).path(path))
}
fn name_c(name: &str) -> Result<CString> {
    if name.is_empty() || matches!(name, "." | "..") || name.contains('/') {
        return Err(Error::new("InvalidPath"));
    }
    CString::new(name).map_err(|_| Error::new("InvalidPath"))
}
fn check(file: &File, directory: bool) -> Result<()> {
    let meta = file.metadata()?;
    // SAFETY: geteuid has no parameters or memory side effects.
    let uid = unsafe { libc::geteuid() };
    let expected = if directory { 0o700 } else { 0o600 };
    // Unlinked after it was opened: the file is gone, not unsafe.
    if !directory && meta.is_file() && meta.nlink() == 0 {
        return Err(Error::new(Error::FILE_NOT_FOUND));
    }
    if meta.uid() != uid
        || meta.mode() & 0o7777 != expected
        || (directory && !meta.is_dir())
        || (!directory && (!meta.is_file() || meta.nlink() != 1))
    {
        return Err(Error::new("UnsafePermissions"));
    }
    Ok(())
}
/// A file whose exclusive lock this process holds, let go when dropped.
///
/// Closing the descriptor is not enough: a process being spawned holds a
/// copy of it until it execs, and with it the lock, so the drop unlocks.
pub struct Locked(File);

impl Locked {
    /// Takes `file`'s exclusive lock, or gives the file back if another holds it.
    pub fn take(file: File) -> Result<std::result::Result<Self, File>> {
        if taken(file.try_lock())? {
            Ok(Ok(Self(file)))
        } else {
            Ok(Err(file))
        }
    }
}

impl Deref for Locked {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(crate) fn taken(tried: std::result::Result<(), std::fs::TryLockError>) -> Result<bool> {
    match tried {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

/// Hooks a test plants to act once a store's opener is waiting for its lock:
/// after a look found it held, before the next.
#[cfg(test)]
pub(crate) mod store_wait {
    use std::{
        path::{Path, PathBuf},
        sync::Mutex,
    };
    type Hook = Box<dyn FnOnce() + Send>;
    static HOOKS: Mutex<Vec<(PathBuf, Hook)>> = Mutex::new(Vec::new());
    /// `hook` runs the first time an opener of the store at `path` waits.
    pub(crate) fn on(path: &Path, hook: impl FnOnce() + Send + 'static) {
        let mut hooks = lh_core::lock(&HOOKS);
        hooks.push((path.to_owned(), Box::new(hook)));
    }
    pub(super) fn waiting(path: &Path) {
        let hook = {
            let mut hooks = lh_core::lock(&HOOKS);
            let found = hooks.iter().position(|(at, _)| at == path);
            found.map(|at| hooks.remove(at).1)
        };
        if let Some(hook) = hook {
            hook();
        }
    }
}

#[cfg(test)]
mod listing {
    use super::*;

    #[test]
    fn a_directory_under_a_root_is_listed_by_name_and_nothing_outside_it() {
        let dir = lh_testkit::tempdir();
        let root = dir.path().join("root");

        fs::create_dir_all(root.join("skill/review")).unwrap();
        fs::write(root.join("skill/SKILL.md"), "how\n").unwrap();
        fs::write(root.join("skill/a"), "x").unwrap();
        fs::write(dir.path().join("secret"), "no").unwrap();
        std::os::unix::fs::symlink(dir.path(), root.join("out")).unwrap();

        let list = |path: &str| listing(&root, Path::new(path));

        assert_eq!(
            list("skill").unwrap().as_deref(),
            Some("SKILL.md  4 bytes\na  1 byte\nreview/\n")
        );
        assert_eq!(list("").unwrap().as_deref(), Some("out/\nskill/\n"));
        assert_eq!(list("skill/review").unwrap().as_deref(), Some("\n"));

        // A file is not a list, and a link out of the root shows nothing.
        assert_eq!(list("skill/a").unwrap(), None);
        assert_eq!(list("out").err().unwrap().name(), "PathEscapes");
        assert_eq!(list("none").err().unwrap().name(), Error::FILE_NOT_FOUND);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn dropping_a_lock_releases_it_while_a_descriptor_copy_lives() {
        let root = lh_testkit::tempdir();
        let path = root.path().join("lock");
        let locked = Locked::take(File::create(&path).unwrap()).unwrap().unwrap();
        let copy = locked.try_clone().unwrap();

        drop(locked);

        let reopened = File::open(&path).unwrap();
        assert!(Locked::take(reopened).unwrap().is_ok());

        drop(copy);
    }

    /// A digest that reads in chunks must equal the one that holds the input,
    /// past the chunk it reads at a time.
    #[test]
    fn a_streamed_digest_matches_the_whole_one() {
        let bytes: Vec<u8> = (0..200 * 1024).map(|at| at as u8).collect();
        assert_eq!(sha256_reader(Cursor::new(&bytes)).unwrap(), sha256(&bytes));
        assert_eq!(sha256_reader(Cursor::new(Vec::new())).unwrap(), sha256(b""));
    }
}
