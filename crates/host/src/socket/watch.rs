//! Native path-change notifications. Names are checked against held identities,
//! never repaired. Ancestor watches detect renaming an otherwise intact root.
use lh_core::error::{Error, Result};
use std::{
    collections::BTreeMap,
    fs, io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::fs::MetadataExt,
    },
    path::{Path, PathBuf},
};

pub struct Watch {
    events: OwnedFd,
    names: Vec<(PathBuf, Option<(u64, u64)>)>,
    raced: bool,
    #[cfg(target_os = "linux")]
    changing: bool,
    #[cfg(target_os = "linux")]
    watched: BTreeMap<i32, Vec<PathBuf>>,
    #[cfg(target_os = "macos")]
    _held: Vec<fs::File>,
}
impl Watch {
    pub(super) fn new(
        root: &Path,
        root_id: (u64, u64),
        socket: &Path,
        socket_id: (u64, u64),
    ) -> Result<Self> {
        let mut names = vec![
            (socket.to_owned(), Some(socket_id)),
            (root.to_owned(), Some(root_id)),
        ];
        for ancestor in root.ancestors().skip(1) {
            let meta = fs::symlink_metadata(ancestor)?;
            names.push((ancestor.to_owned(), Some((meta.dev(), meta.ino()))));
        }
        let watch = Self::register(names, false)?;
        if !watch.identities() {
            return Err(Error::new("SocketChanged"));
        }
        Ok(watch)
    }
    /// Watch existing identities and absent names, including their ancestors.
    /// Creation/replacement during registration leaves an invalid watch: its
    /// caller must re-snapshot, not sleep or silently adopt the new identity.
    pub fn paths(paths: &[PathBuf]) -> Result<Self> {
        let mut names = BTreeMap::new();
        for path in paths {
            for name in path.ancestors() {
                if names.contains_key(name) {
                    continue;
                }
                let identity = match fs::symlink_metadata(name) {
                    Ok(meta) => Some((meta.dev(), meta.ino())),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error.into()),
                };
                names.insert(name.to_owned(), identity);
            }
        }
        Self::register(names.into_iter().collect(), true)
    }
    fn register(names: Vec<(PathBuf, Option<(u64, u64)>)>, changing: bool) -> Result<Self> {
        #[cfg(target_os = "macos")]
        let watch = {
            use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
            let events = queue()?;
            let mut held = Vec::with_capacity(names.len());
            let mut raced = false;
            for (path, identity) in &names {
                let Some(identity) = identity else {
                    continue;
                };
                let opened = fs::symlink_metadata(path).and_then(|meta| {
                    if meta.file_type().is_socket() {
                        // macOS cannot open socket names, even with O_EVTONLY.
                        // Keep their identities; the watched parent's NOTE_WRITE
                        // wakes validation when a name is removed or replaced.
                        return Ok((None, meta));
                    }
                    let file = fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_EVTONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW)
                        .open(path)?;
                    let meta = file.metadata()?;
                    Ok((Some(file), meta))
                });
                let (file, meta) = match opened {
                    Ok(opened) => opened,
                    Err(error) if changing && error.kind() == io::ErrorKind::NotFound => {
                        raced = true;
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                if (meta.dev(), meta.ino()) != *identity {
                    if !changing {
                        return Err(Error::new("SocketChanged"));
                    }
                    raced = true;
                }
                let Some(file) = file else {
                    continue;
                };
                vnode(
                    &events,
                    &file,
                    libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_WRITE | libc::NOTE_REVOKE,
                )?;
                held.push(file);
            }
            Self {
                events,
                names,
                raced,
                _held: held,
            }
        };
        #[cfg(target_os = "linux")]
        let watch = {
            use std::{ffi::CString, os::unix::ffi::OsStrExt};
            // SAFETY: inotify_init1 takes flags, returns a new owned descriptor.
            let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
            if fd < 0 {
                return Err(io::Error::last_os_error().into());
            }
            // SAFETY: successful init returned this sole owned descriptor.
            let events = unsafe { OwnedFd::from_raw_fd(fd) };
            let mut watched: BTreeMap<i32, Vec<PathBuf>> = BTreeMap::new();
            let mut raced = false;
            for (path, identity) in &names {
                if identity.is_none() {
                    continue;
                }
                let name = CString::new(path.as_os_str().as_bytes())
                    .map_err(|_| Error::new("InvalidPath"))?;
                // SAFETY: valid queue and terminated pathname; no retained pointer.
                let wd = unsafe {
                    libc::inotify_add_watch(
                        fd,
                        name.as_ptr(),
                        libc::IN_DELETE_SELF
                            | libc::IN_MOVE_SELF
                            | libc::IN_DELETE
                            | libc::IN_MOVED_FROM
                            | libc::IN_MOVED_TO
                            | libc::IN_CREATE
                            | libc::IN_ATTRIB
                            | libc::IN_DONT_FOLLOW,
                    )
                };
                if wd < 0 {
                    let error = io::Error::last_os_error();
                    if changing && error.kind() == io::ErrorKind::NotFound {
                        raced = true;
                        continue;
                    }
                    return Err(error.into());
                }
                watched.entry(wd).or_default().push(path.clone());
            }
            Self {
                events,
                names,
                raced,
                changing,
                watched,
            }
        };
        Ok(watch)
    }
    pub fn fd(&self) -> RawFd {
        self.events.as_raw_fd()
    }
    /// Identity captured before registration, not a fresh pathname lookup.
    pub fn identity(&self, path: &Path) -> Option<(u64, u64)> {
        self.names
            .iter()
            .find(|(name, _)| name == path)
            .and_then(|(_, id)| *id)
    }
    fn identities(&self) -> bool {
        self.names
            .iter()
            .all(|(path, id)| match (fs::symlink_metadata(path), id) {
                (Ok(meta), Some(id)) => (meta.dev(), meta.ino()) == *id,
                (Err(error), None) => error.kind() == io::ErrorKind::NotFound,
                _ => false,
            })
    }
    /// Drain notifications without blocking, then check the original names.
    /// Errors/overflow are conservative: identity revalidation is mandatory.
    pub fn valid(&self) -> bool {
        if self.raced {
            return false;
        }
        #[cfg(target_os = "macos")]
        {
            let zero = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            for _ in 0..64 {
                // SAFETY: kevent is a C value valid when zero initialized.
                let mut event: libc::kevent = unsafe { std::mem::zeroed() };
                // SAFETY: one writable output event; zero timeout, no input events.
                let n =
                    unsafe { libc::kevent(self.fd(), std::ptr::null(), 0, &mut event, 1, &zero) };
                if n < 0 {
                    return false;
                }
                if n == 0 {
                    break;
                }
                if event.flags & libc::EV_ERROR != 0
                    || event.fflags & (libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE)
                        != 0
                {
                    return false;
                }
            }
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt;
            let mut bytes = [0u8; 8192];
            for _ in 0..16 {
                // SAFETY: valid nonblocking descriptor and full writable byte buffer.
                let n = unsafe { libc::read(self.fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
                if n < 0 {
                    if io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock {
                        return false;
                    }
                    break;
                }
                if n == 0 {
                    return false;
                }
                let mut at = 0;
                while at + std::mem::size_of::<libc::inotify_event>() <= n as usize {
                    // SAFETY: the initialized read prefix contains a complete C
                    // header here; read_unaligned permits our byte-array alignment.
                    let event = unsafe {
                        std::ptr::read_unaligned(
                            bytes.as_ptr().add(at).cast::<libc::inotify_event>(),
                        )
                    };
                    let start = at + std::mem::size_of::<libc::inotify_event>();
                    let end = start + event.len as usize;
                    if end > n as usize {
                        return false;
                    }
                    if self.changing
                        && event.mask
                            & (libc::IN_DELETE
                                | libc::IN_CREATE
                                | libc::IN_MOVED_FROM
                                | libc::IN_MOVED_TO)
                            != 0
                    {
                        let name = &bytes[start..end];
                        let name = &name[..name
                            .iter()
                            .position(|byte| *byte == 0)
                            .unwrap_or(name.len())];
                        let name = std::ffi::OsStr::from_bytes(name);
                        if self.watched.get(&event.wd).is_some_and(|paths| {
                            paths.iter().any(|path| {
                                let changed = path.join(name);
                                self.names.iter().any(|(expected, _)| *expected == changed)
                            })
                        }) {
                            return false;
                        }
                    }
                    if event.mask
                        & (libc::IN_DELETE_SELF
                            | libc::IN_MOVE_SELF
                            | libc::IN_IGNORED
                            | libc::IN_Q_OVERFLOW)
                        != 0
                    {
                        return false;
                    }
                    at += std::mem::size_of::<libc::inotify_event>() + event.len as usize;
                }
            }
        }
        self.identities()
    }
}

/// Unlock completion for a foreign writer. It owns no runtime/parent state.
/// Linux has no flock-unlock event: at most 32 coalesced kernel waiters may
/// outlive their callers, retaining only the held inode and completion pipe.
pub struct LockWatch {
    #[cfg(target_os = "macos")]
    events: OwnedFd,
    #[cfg(target_os = "macos")]
    _held: fs::File,
    #[cfg(target_os = "macos")]
    ready: bool,
    #[cfg(target_os = "linux")]
    state: std::sync::Arc<LockState>,
}
#[cfg(target_os = "linux")]
struct LockState {
    identity: (u64, u64),
    event: std::os::unix::net::UnixStream,
    result: std::sync::Mutex<Option<Result<()>>>,
}
#[cfg(target_os = "linux")]
type LockPool = std::sync::Mutex<Vec<std::sync::Weak<LockState>>>;
#[cfg(target_os = "linux")]
static LOCKS: LockPool = std::sync::Mutex::new(Vec::new());

impl LockWatch {
    pub fn new(path: &Path, expected: (u64, u64)) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let held = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)?;
        let meta = held.metadata()?;
        if (meta.dev(), meta.ino()) != expected {
            return Err(Error::new("ChildChanged"));
        }
        #[cfg(target_os = "macos")]
        {
            let events = queue()?;
            // NOTE_FUNLOCK covers both explicit unlock and final close.
            vnode(
                &events,
                &held,
                libc::NOTE_FUNLOCK | libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE,
            )?;
            // Register BEFORE checking: unlock between registration and this
            // nonblocking check is either queued or already observable.
            let ready = shared_lock(&held, true)?;
            Ok(Self {
                events,
                _held: held,
                ready,
            })
        }
        #[cfg(target_os = "linux")]
        {
            Self::linux(held, expected, &LOCKS)
        }
    }
    #[cfg(target_os = "linux")]
    fn linux(held: fs::File, identity: (u64, u64), pool: &LockPool) -> Result<Self> {
        use std::sync::Arc;
        let mut locks = lh_core::lock(pool);
        // Completed registrations must not mask a subsequent writer on
        // the same inode. Pending ones coalesce even after caller cancel.
        locks.retain(|weak| {
            weak.upgrade()
                .is_some_and(|state| lh_core::lock(&state.result).is_none())
        });
        if let Some(state) = locks
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .find(|state| state.identity == identity)
        {
            return Ok(Self { state });
        }
        if locks.len() >= 32 {
            return Err(Error::new("ChildWatchLimit"));
        }
        let (event, done) = std::os::unix::net::UnixStream::pair()?;
        event.set_nonblocking(true)?;
        let state = Arc::new(LockState {
            identity,
            event,
            result: std::sync::Mutex::new(None),
        });
        let worker = state.clone();
        let _worker = std::thread::Builder::new()
            .name("lh-child-unlock".into())
            .spawn(move || {
                let result = shared_lock(&held, false).map(|_| ());
                // The probe unlocks BEFORE publishing readiness.
                drop(held);
                *lh_core::lock(&worker.result) = Some(result);
                // EOF is level-readable for every coalesced subscriber; none
                // drains it. Dropping a caller never joins this kernel wait.
                drop(done);
            })?;
        locks.push(Arc::downgrade(&state));
        Ok(Self { state })
    }
    pub fn fd(&self) -> RawFd {
        #[cfg(target_os = "macos")]
        {
            self.events.as_raw_fd()
        }
        #[cfg(target_os = "linux")]
        {
            self.state.event.as_raw_fd()
        }
    }
    /// Nonblocking completion. Errors are explicit, never an idle child fact.
    pub fn completed(&mut self) -> Result<bool> {
        #[cfg(target_os = "macos")]
        {
            if self.ready {
                return Ok(true);
            }
            let zero = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: all-zero kevent is a valid writable C output value.
            let mut event: libc::kevent = unsafe { std::mem::zeroed() };
            // SAFETY: one writable output slot and zero timeout; no input.
            let n = unsafe { libc::kevent(self.fd(), std::ptr::null(), 0, &mut event, 1, &zero) };
            if n < 0 {
                return Err(io::Error::last_os_error().into());
            }
            if n > 0 && event.flags & libc::EV_ERROR != 0 {
                return Err(io::Error::from_raw_os_error(event.data as i32).into());
            }
            self.ready = n > 0;
            Ok(self.ready)
        }
        #[cfg(target_os = "linux")]
        {
            match &*lh_core::lock(&self.state.result) {
                Some(result) => result.clone().map(|()| true),
                None => Ok(false),
            }
        }
    }
}
#[cfg(target_os = "macos")]
fn queue() -> Result<OwnedFd> {
    // SAFETY: kqueue returns a new, solely owned descriptor.
    let fd = unsafe { libc::kqueue() };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: successful kqueue returned this descriptor to us.
    let events = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: the descriptor remains owned and live here.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(events)
}
#[cfg(target_os = "macos")]
fn vnode(events: &OwnedFd, held: &fs::File, notes: u32) -> Result<()> {
    let change = libc::kevent {
        ident: held.as_raw_fd() as libc::uintptr_t,
        filter: libc::EVFILT_VNODE,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags: notes,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: one initialized registration, live queue and held inode; no
    // output or retained pointer. The caller keeps the file with the watch.
    if unsafe {
        libc::kevent(
            events.as_raw_fd(),
            &change,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    } < 0
    {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}
/// Waits or checks for a writer to let go, then lets go of the shared probe.
fn shared_lock(file: &fs::File, nonblocking: bool) -> Result<bool> {
    let acquired = if nonblocking {
        crate::file::taken(file.try_lock_shared())?
    } else {
        loop {
            match file.lock_shared() {
                Ok(()) => break true,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
    };

    if acquired {
        file.unlock()?;
    }

    Ok(acquired)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{clock::Wake, file::Locked};
    use lh_testkit::tempdir;

    fn identity(path: &Path) -> (u64, u64) {
        let meta = fs::metadata(path).unwrap();
        (meta.dev(), meta.ino())
    }
    fn ready(fd: RawFd) {
        assert!(
            Wake::new().unwrap().wait_on(&[fd], Some(lh_testkit::HANG)),
            "missing kernel event"
        );
    }
    #[test]
    fn path_registration_covers_missing_names_and_replacement_back_to_the_original() {
        let tmp = tempdir();
        let log = tmp.path().join("agents/child/conversation.jsonl");
        let missing = Watch::paths(std::slice::from_ref(&log)).unwrap();
        assert!(missing.valid());
        assert_eq!(missing.identity(&log), None);
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, b"old").unwrap();
        ready(missing.fd());
        assert!(
            !missing.valid(),
            "creation after registration is not adopted"
        );
        let watch = Watch::paths(std::slice::from_ref(&log)).unwrap();
        let original = identity(&log);
        let away = log.with_extension("away");
        fs::rename(&log, &away).unwrap();
        fs::write(&log, b"replacement").unwrap();
        fs::remove_file(&log).unwrap();
        fs::rename(&away, &log).unwrap();
        assert_eq!(
            identity(&log),
            original,
            "literal restoration of the original inode"
        );
        ready(watch.fd());
        assert!(
            !watch.valid(),
            "a replacement-back race must re-arm the registrations"
        );
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn socket_registration_keeps_captured_identities_and_missing_name_races() {
        use std::os::unix::net::UnixListener;
        let tmp = tempdir();
        let path = tmp.path().join("runtime.sock");
        let _listener = UnixListener::bind(&path).unwrap();
        let original = identity(&path);
        let names = vec![
            (path.clone(), Some(original)),
            (tmp.path().to_owned(), Some(identity(tmp.path()))),
        ];
        fs::remove_file(&path).unwrap();
        let _replacement = UnixListener::bind(&path).unwrap();
        assert_ne!(identity(&path), original);
        assert_eq!(
            Watch::register(names.clone(), false).err().unwrap().name(),
            "SocketChanged"
        );
        let replaced = Watch::register(names.clone(), true).unwrap();
        assert!(
            replaced.raced,
            "replacement during registration is retained"
        );
        assert_eq!(replaced.identity(&path), Some(original));
        assert!(!replaced.valid());
        fs::remove_file(&path).unwrap();
        let missing = Watch::register(names, true).unwrap();
        assert!(
            missing.raced,
            "disappearance during registration is retained"
        );
        assert_eq!(missing.identity(&path), Some(original));
        assert!(!missing.valid());
    }
    #[test]
    fn foreign_unlock_and_close_are_events_without_any_journal_write() {
        let tmp = tempdir();
        for close in [false, true] {
            let path = tmp.path().join(if close { "close" } else { "unlock" });
            let writer = Locked::take(fs::File::create(&path).unwrap())
                .unwrap()
                .unwrap();
            let mut watch = LockWatch::new(&path, identity(&path)).unwrap();
            assert!(!watch.completed().unwrap());
            let copy = if close {
                None
            } else {
                Some(writer.try_clone().unwrap())
            };

            drop(writer);
            ready(watch.fd());
            assert!(watch.completed().unwrap());
            assert_eq!(
                fs::metadata(path).unwrap().len(),
                0,
                "no append supplied the wake"
            );
            // The copy stays open until AFTER the event and completion
            // assertions, so close alone could not have released the lock.
            drop(copy);
        }
    }
    #[test]
    fn a_lock_registration_never_adopts_a_replacement_inode() {
        let tmp = tempdir();
        let path = tmp.path().join("log");
        fs::write(&path, b"old").unwrap();
        let expected = identity(&path);
        fs::rename(&path, tmp.path().join("old")).unwrap();
        fs::write(&path, b"new").unwrap();
        assert_eq!(
            LockWatch::new(&path, expected).err().unwrap().name(),
            "ChildChanged"
        );
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_waits_coalesce_and_remain_charged_after_every_caller_drops() {
        use std::sync::Arc;
        let tmp = tempdir();
        let pool = LockPool::new(Vec::new());
        let path = tmp.path().join("log");
        let writer = Locked::take(fs::File::create(&path).unwrap())
            .unwrap()
            .unwrap();
        let make =
            || LockWatch::linux(fs::File::open(&path).unwrap(), identity(&path), &pool).unwrap();
        let first = make();
        let second = make();
        assert!(Arc::ptr_eq(&first.state, &second.state));
        let retained = Arc::downgrade(&first.state);
        drop(first);
        drop(second);
        assert!(
            retained.upgrade().is_some(),
            "cancel must not discard a blocked kernel waiter"
        );
        let mut again = make();
        assert!(Arc::ptr_eq(&again.state, &retained.upgrade().unwrap()));
        assert_eq!(pool.lock().unwrap().len(), 1);
        drop(writer);
        ready(again.fd());
        assert!(again.completed().unwrap());
        // Even an old live subscriber cannot hide a new writer on this inode.
        let writer = Locked::take(fs::File::open(&path).unwrap())
            .unwrap()
            .unwrap();
        let mut next = make();
        assert!(!Arc::ptr_eq(&again.state, &next.state));
        assert!(!next.completed().unwrap());
        drop(writer);
        ready(next.fd());
        assert!(next.completed().unwrap());
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_pool_refuses_the_thirty_third_distinct_still_locked_inode() {
        let tmp = tempdir();
        let pool = LockPool::new(Vec::new());
        let mut writers = Vec::new();
        let mut watches = Vec::new();
        for index in 0..32 {
            let path = tmp.path().join(index.to_string());
            let writer = Locked::take(fs::File::create(&path).unwrap())
                .unwrap()
                .unwrap();
            watches.push(
                LockWatch::linux(fs::File::open(&path).unwrap(), identity(&path), &pool).unwrap(),
            );
            writers.push(writer);
        }
        let path = tmp.path().join("extra");
        let writer = Locked::take(fs::File::create(&path).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            LockWatch::linux(fs::File::open(&path).unwrap(), identity(&path), &pool)
                .err()
                .unwrap()
                .name(),
            "ChildWatchLimit"
        );
        let survivors: Vec<_> = watches
            .iter()
            .map(|watch| std::sync::Arc::downgrade(&watch.state))
            .collect();
        drop(watches);
        assert_eq!(
            survivors
                .iter()
                .filter(|weak| weak.upgrade().is_some())
                .count(),
            32
        );
        assert_eq!(
            pool.lock().unwrap().len(),
            32,
            "teardown did not free live reservations"
        );
        drop(writers);
        drop(writer);
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_kernel_completion_is_not_an_idle_child_fact() {
        let (event, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut watch = LockWatch {
            state: std::sync::Arc::new(LockState {
                identity: (1, 2),
                event,
                result: std::sync::Mutex::new(Some(Err(Error::new("SyntheticLockFailure")))),
            }),
        };
        assert_eq!(
            watch.completed().unwrap_err().name(),
            "SyntheticLockFailure"
        );
    }
}
