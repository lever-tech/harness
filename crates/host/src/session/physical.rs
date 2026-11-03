//! Physical session I/O accounting at Read/ReadAt, below buffering. Observers
//! are root-scoped and cross-thread; no rendered, decoded, or socket byte is
//! accepted as a substitute. Production builds retain no observer state.
use std::{
    fs,
    io::{self, Read, Seek, SeekFrom},
    ops::Deref,
    path::Path,
};

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Validation,
    Journal,
    Marker,
}

pub(super) struct Reader<R> {
    inner: R,
    #[cfg(any(test, feature = "testing"))]
    path: std::path::PathBuf,
    #[cfg(any(test, feature = "testing"))]
    kind: Kind,
}
impl<R> Reader<R> {
    pub(super) fn new(inner: R, path: &Path, kind: Kind) -> Self {
        #[cfg(not(any(test, feature = "testing")))]
        let _ = (path, kind);
        Self {
            inner,
            #[cfg(any(test, feature = "testing"))]
            path: path.to_owned(),
            #[cfg(any(test, feature = "testing"))]
            kind,
        }
    }
    fn count(&self, bytes: usize) {
        #[cfg(any(test, feature = "testing"))]
        measured::count(&self.path, self.kind, bytes as u64);
        #[cfg(not(any(test, feature = "testing")))]
        let _ = bytes;
    }
}
impl<R: Read> Read for Reader<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(bytes)?;
        self.count(count);
        Ok(count)
    }
}
/// All read-only session files use this type, including helper/marker reads.
pub(super) struct File(Reader<fs::File>);
impl File {
    pub(super) fn new(file: fs::File, path: &Path, kind: Kind) -> Self {
        Self(Reader::new(file, path, kind))
    }
    /// Path-only test probes obey the same private-file checks as production
    /// callers, which keep their verified Directory and construct File directly.
    #[cfg(test)]
    pub(super) fn open(path: impl AsRef<Path>) -> lh_core::error::Result<Self> {
        use crate::file::{Directory, Open};
        use lh_core::error::Error;

        let path = path.as_ref();
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let dir = Directory::open(parent)?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(Error::new("InvalidPath"))?;
        let kind = if path.file_name() == Some(std::ffi::OsStr::new(super::LOG)) {
            Kind::Journal
        } else {
            Kind::Marker
        };
        Ok(Self::new(dir.file(name, Open::Read)?, path, kind))
    }
}
impl Deref for File {
    type Target = fs::File;
    fn deref(&self) -> &Self::Target {
        &self.0.inner
    }
}
impl Read for File {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.0.read(bytes)
    }
}
impl Read for &File {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let count = (&self.0.inner).read(bytes)?;
        self.0.count(count);
        Ok(count)
    }
}
impl Seek for File {
    fn seek(&mut self, at: SeekFrom) -> io::Result<u64> {
        self.0.inner.seek(at)
    }
}
impl std::os::unix::fs::FileExt for File {
    fn read_at(&self, bytes: &mut [u8], at: u64) -> io::Result<usize> {
        let count = self.0.inner.read_at(bytes, at)?;
        self.0.count(count);
        Ok(count)
    }
    fn write_at(&self, bytes: &[u8], at: u64) -> io::Result<usize> {
        self.0.inner.write_at(bytes, at)
    }
}

#[cfg(any(test, feature = "testing"))]
pub mod measured {
    use super::Kind;
    use std::{
        path::{Path, PathBuf},
        sync::{Arc, Mutex, Weak},
    };
    /// Actual returned bytes; Validation is counted separately, never silently
    /// subtracted from the total. Journal includes refills and rereads.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Counts {
        pub validation: u64,
        pub journal: u64,
        pub markers: u64,
        pub reads: u64,
    }
    impl Counts {
        pub fn views(self) -> u64 {
            self.journal + self.markers
        }
        pub fn total(self) -> u64 {
            self.validation + self.views()
        }
    }
    struct Watch {
        root: PathBuf,
        counts: Mutex<Counts>,
    }
    static WATCHES: Mutex<Vec<Weak<Watch>>> = Mutex::new(Vec::new());
    pub struct Observer(Arc<Watch>);
    impl Observer {
        pub fn new(root: &Path) -> Self {
            let watch = Arc::new(Watch {
                root: root.to_owned(),
                counts: Mutex::new(Counts::default()),
            });
            let mut watches = lh_core::lock(&WATCHES);
            watches.retain(|watch| watch.strong_count() > 0);
            watches.push(Arc::downgrade(&watch));
            Self(watch)
        }
        pub fn counts(&self) -> Counts {
            *lh_core::lock(&self.0.counts)
        }
    }
    pub(super) fn count(path: &Path, kind: Kind, bytes: u64) {
        for watch in lh_core::lock(&WATCHES).iter().filter_map(Weak::upgrade) {
            if path.starts_with(&watch.root) {
                let mut counts = lh_core::lock(&watch.counts);
                counts.reads += 1;
                match kind {
                    Kind::Validation => counts.validation += bytes,
                    Kind::Journal => counts.journal += bytes,
                    Kind::Marker => counts.markers += bytes,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;
    #[test]
    fn actual_read_at_rereads_and_other_threads_are_counted_separately() {
        let root = lh_testkit::tempdir();
        let path = root.path().join(super::super::LOG);
        crate::file::create_file(&path, &[b'x'; 9000]).unwrap();
        let observed = measured::Observer::new(root.path());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let file = File::open(&path).unwrap();
                let mut bytes = [0; 32];
                file.read_exact_at(&mut bytes, 0).unwrap();
                file.read_exact_at(&mut bytes, 0).unwrap();
            });
        });
        assert_eq!(
            observed.counts().journal,
            64,
            "rereads are physical bytes, not suffix progress"
        );
        let file = fs::File::open(&path).unwrap();
        let mut cold = Reader::new(file, &path, Kind::Validation);
        assert_eq!(io::copy(&mut cold, &mut io::sink()).unwrap(), 9000);
        assert_eq!(observed.counts().validation, 9000);
        assert_eq!(observed.counts().total(), 9064);
    }
}
