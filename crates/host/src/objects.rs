//! A session's values on disk: immutable files named by the SHA-256 of their
//! bytes.
//!
//! An object is written under a temporary name, synced, renamed to its
//! digest, and the directory synced: a name that exists holds all its bytes.
//! No object is opened for writing again. This module knows bytes and
//! digests; it knows nothing of calls, names or tools.
use crate::{
    error::PathLabel,
    file::{self, Directory, Open},
};
use lh_core::{
    error::{Error, Result},
    value::{Id, Kind, Lines, Ref},
};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

/// The store's directory inside a session's.
pub const DIRECTORY: &str = "objects";

/// What an unfinished object is called until it has a digest.
const TEMPORARY: &str = "tmp-";

pub struct Objects {
    dir: Directory,
}

impl Objects {
    /// Opens a session's store, making it on first use.
    pub fn open(session: &Path) -> Result<Self> {
        let path = session.join(DIRECTORY);

        let dir = match Directory::open(&path) {
            Ok(dir) => dir,
            Err(_) => match Directory::create(&path) {
                Ok(dir) => {
                    file::sync_directory(session)?;
                    dir
                }
                // Another worker may have made the store between the open
                // and the create.
                Err(error) => Directory::open(&path).map_err(|_| error)?,
            },
        };

        Ok(Self { dir })
    }

    /// Where an object's bytes are, for a program that reads them itself.
    pub fn path(&self, id: &Id) -> PathBuf {
        self.dir.path().join(id.as_str())
    }

    /// Begins an object that keeps at most `limit` bytes.
    pub fn writer(&self, limit: u64) -> Result<Writer<'_>> {
        let name = format!("{TEMPORARY}{}", file::random()?);
        let file = self.dir.file(&name, Open::New)?;

        Ok(Writer {
            objects: self,
            file: Some(file),
            name,
            hash: ring::digest::Context::new(&ring::digest::SHA256),
            bytes: 0,
            limit,
            clipped: false,
            lines: Lines::default(),
        })
    }

    /// Stores bytes held in memory. More than `limit` is an error: bytes in
    /// hand are never cut short silently.
    pub fn put(&self, bytes: &[u8], limit: u64, kind: Kind) -> Result<Ref> {
        if bytes.len() as u64 > limit {
            return Err(Error::new("ValueLimit"));
        }

        let mut writer = self.writer(limit)?;
        writer.write_all(bytes)?;
        writer.finish(kind, None, false)
    }

    /// Copies everything `source` yields into the store: what a mutable file
    /// held at this moment. A source over `limit` is an error and stores
    /// nothing: a snapshot is whole or absent.
    pub fn snapshot(&self, mut source: impl Read, limit: u64, kind: Kind) -> Result<Ref> {
        let mut writer = self.writer(limit)?;
        let mut chunk = [0_u8; 64 * 1024];

        loop {
            let read = match source.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            };

            writer.write_all(&chunk[..read])?;

            if writer.clipped {
                return Err(Error::new("ValueLimit"));
            }
        }

        writer.finish(kind, None, false)
    }

    /// Opens an object's bytes by digest, returning `Ok(None)` when absent.
    pub fn open_id(&self, id: &Id) -> Result<Option<File>> {
        file::missing(self.dir.file(id.as_str(), Open::Read))
    }

    /// Opens a value's bytes for reading. An object that is missing, or not
    /// as long as the reference says, is lost: nothing stands in for it.
    pub fn read(&self, value: &Ref) -> Result<File> {
        let lost = || Error::new("ValueLost").path(self.path(&value.id));

        let file = (self.dir.file(value.id.as_str(), Open::Read)).map_err(|_| lost())?;
        let length = file.metadata().map_err(|_| lost())?.len();

        match length == value.bytes {
            true => Ok(file),
            false => Err(lost()),
        }
    }

    /// Reads the object back and checks its bytes against its name.
    pub fn verify(&self, value: &Ref) -> Result<()> {
        let file = self.read(value)?;
        let digest = file::sha256_reader(file)?;

        match Id::of(&digest) == value.id {
            true => Ok(()),
            false => Err(Error::new("ValueLost").path(self.path(&value.id))),
        }
    }

    /// Removes what unfinished writers left. Only for a store nothing is
    /// writing to: a session being opened. Returns how many it removed.
    pub fn sweep(&self) -> Result<usize> {
        let mut removed = 0;

        for name in self.dir.entries()? {
            if name.starts_with(TEMPORARY) {
                self.dir.remove(&name)?;
                removed += 1;
            }
        }

        if removed > 0 {
            self.dir.sync()?;
        }
        Ok(removed)
    }
}

/// An object being written. It keeps the first `limit` bytes and counts
/// itself clipped when there were more; `finish` gives it its name, and a
/// writer dropped before that leaves nothing behind.
pub struct Writer<'a> {
    objects: &'a Objects,
    file: Option<File>,
    name: String,
    hash: ring::digest::Context,
    bytes: u64,
    limit: u64,
    clipped: bool,
    lines: Lines,
}

impl Writer<'_> {
    /// Whether more was written than the object keeps.
    pub fn clipped(&self) -> bool {
        self.clipped
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Makes the object durable under its digest. It is partial when the
    /// caller says the source ended early, or when the writer clipped it.
    pub fn finish(mut self, kind: Kind, media: Option<String>, partial: bool) -> Result<Ref> {
        let file = self.file.take().expect("a writer finishes once");
        let hash = std::mem::replace(
            &mut self.hash,
            ring::digest::Context::new(&ring::digest::SHA256),
        );

        let digest = hash.finish();
        let digest: [u8; 32] = digest.as_ref().try_into().expect("a 32-byte digest");
        let id = Id::of(&digest);

        file::sync(&file)?;
        drop(file);

        // Renaming over an object that exists replaces equal bytes by equal
        // bytes: storing the same value twice is one object.
        self.objects.dir.rename(&self.name, id.as_str())?;
        self.objects.dir.sync()?;

        let partial = partial || self.clipped;

        Ok(Ref {
            id,
            kind,
            bytes: self.bytes,
            media,
            partial,
            lines: self.lines.count(partial),
        })
    }
}

impl Write for Writer<'_> {
    /// Takes every byte offered and keeps those under the limit, so a
    /// producer is drained to its end and the object says it was clipped.
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let room = self.limit - self.bytes;
        let keep = bytes.len().min(usize::try_from(room).unwrap_or(usize::MAX));

        if keep < bytes.len() {
            self.clipped = true;
        }

        let file = self.file.as_mut().expect("an unfinished writer");
        file.write_all(&bytes[..keep])?;

        self.hash.update(&bytes[..keep]);
        self.lines.take(&bytes[..keep]);
        self.bytes += keep as u64;

        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        if self.file.take().is_some() {
            let _ = self.objects.dir.remove(&self.name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::digest;

    fn names(objects: &Objects) -> Vec<String> {
        let mut names = objects.dir.entries().unwrap();
        names.sort();
        names
    }

    fn bytes_of(objects: &Objects, value: &Ref) -> Vec<u8> {
        let file = objects.read(value).unwrap();
        file::read_all(file, 1 << 20).unwrap()
    }

    #[test]
    fn a_value_is_named_by_the_digest_of_its_bytes_and_reads_back_exactly() {
        let session = lh_testkit::tempdir();
        let objects = Objects::open(session.path()).unwrap();

        let value = objects.put(b"hello\n", 64, Kind::Bytes).unwrap();

        assert_eq!(value.id.as_str(), digest::hex(&file::sha256(b"hello\n")));
        assert_eq!((value.bytes, value.partial), (6, false));
        assert_eq!(bytes_of(&objects, &value), b"hello\n");
        assert_eq!(names(&objects), [value.id.as_str()]);
        assert_eq!(
            objects.path(&value.id),
            session.path().join("objects").join(value.id.as_str())
        );
        objects.verify(&value).unwrap();
    }

    #[test]
    fn empty_bytes_are_a_value() {
        let session = lh_testkit::tempdir();
        let objects = Objects::open(session.path()).unwrap();

        let value = objects.put(b"", 0, Kind::Bytes).unwrap();

        assert_eq!(value.bytes, 0);
        assert_eq!(bytes_of(&objects, &value), b"");
    }

    #[test]
    fn the_same_bytes_twice_are_one_object_and_a_reopened_store_holds_it() {
        let session = lh_testkit::tempdir();
        let objects = Objects::open(session.path()).unwrap();

        let text = objects.put(b"{}", 64, Kind::Bytes).unwrap();
        let json = objects.put(b"{}", 64, Kind::Json).unwrap();

        assert_eq!(text.id, json.id);
        assert_ne!(text, json);
        assert_eq!(names(&objects).len(), 1);

        let reopened = Objects::open(session.path()).unwrap();
        assert_eq!(bytes_of(&reopened, &json), b"{}");
    }

    #[test]
    fn a_writer_keeps_the_limit_and_says_when_there_was_more() {
        let session = lh_testkit::tempdir();
        let objects = Objects::open(session.path()).unwrap();

        let mut exact = objects.writer(4).unwrap();
        exact.write_all(b"ab").unwrap();
        exact.write_all(b"cd").unwrap();
        assert!(!exact.clipped());
        let exact = exact.finish(Kind::Bytes, None, false).unwrap();
        assert_eq!((exact.bytes, exact.partial), (4, false));

        let mut over = objects.writer(4).unwrap();
        over.write_all(b"abc").unwrap();
        over.write_all(b"def").unwrap();
        over.write_all(b"ghi").unwrap();
        assert!(over.clipped());
        assert_eq!(over.bytes(), 4);
        let over = over.finish(Kind::Bytes, None, false).unwrap();

        assert_eq!((over.bytes, over.partial), (4, true));
        assert_eq!(over.id, exact.id);
        assert_eq!(bytes_of(&objects, &over), b"abcd");
    }

    #[test]
    fn a_source_that_ended_early_is_partial_because_its_writer_says_so() {
        let session = lh_testkit::tempdir();
        let objects = Objects::open(session.path()).unwrap();

        let mut writer = objects.writer(64).unwrap();
        writer.write_all(b"half").unwrap();
        let value = writer
            .finish(Kind::Bytes, Some("text/plain".into()), true)
            .unwrap();

        assert!(value.partial);
        assert_eq!(value.media.as_deref(), Some("text/plain"));
    }

    #[test]
    fn a_reference_counts_the_lines_of_text_and_of_nothing_else() {
        let session = lh_testkit::tempdir();
        let objects = Objects::open(session.path()).unwrap();
        let lines = |bytes: &[u8]| objects.put(bytes, 64, Kind::Bytes).unwrap().lines;

        assert_eq!(lines(b""), Some(0));
        assert_eq!(lines(b"one\ntwo\nopen"), Some(2));
        assert_eq!(lines(b"\x89PNG\n\xff\n"), None);

        // Text cut inside a character is text still, the cut being known.
        let mut cut = objects.writer(3).unwrap();
        cut.write_all("a\n\u{436}\u{434}\n".as_bytes()).unwrap();
        let cut = cut.finish(Kind::Bytes, None, false).unwrap();

        assert_eq!((cut.bytes, cut.partial, cut.lines), (3, true, Some(1)));

        // Whole bytes that end inside one are not.
        assert_eq!(lines(&"\u{436}".as_bytes()[..1]), None);
    }

    #[test]
    fn bytes_in_hand_and_snapshots_are_whole_or_absent() {
        let session = lh_testkit::tempdir();
        let objects = Objects::open(session.path()).unwrap();

        let at = objects.snapshot(&b"abcd"[..], 4, Kind::Bytes).unwrap();
        assert_eq!((at.bytes, at.partial), (4, false));
        objects.dir.remove(at.id.as_str()).unwrap();

        let over = objects.snapshot(&b"abcde"[..], 4, Kind::Bytes).unwrap_err();
        assert_eq!(over.name(), "ValueLimit");

        let over = objects.put(b"abcde", 4, Kind::Bytes).unwrap_err();
        assert_eq!(over.name(), "ValueLimit");

        assert_eq!(names(&objects), [""; 0]);
    }

    #[test]
    fn a_dropped_writer_leaves_nothing_and_a_sweep_removes_what_a_crash_left() {
        let session = lh_testkit::tempdir();
        let objects = Objects::open(session.path()).unwrap();
        let kept = objects.put(b"kept", 64, Kind::Bytes).unwrap();

        let mut writer = objects.writer(64).unwrap();
        writer.write_all(b"abandoned").unwrap();
        assert_eq!(names(&objects).len(), 2);
        drop(writer);
        assert_eq!(names(&objects), [kept.id.as_str()]);

        // A crash drops nothing: the temporary file stays.
        let crashed = objects.writer(64).unwrap();
        std::mem::forget(crashed);
        assert_eq!(names(&objects).len(), 2);

        let reopened = Objects::open(session.path()).unwrap();
        assert_eq!(reopened.sweep().unwrap(), 1);
        assert_eq!(reopened.sweep().unwrap(), 0);
        assert_eq!(names(&reopened), [kept.id.as_str()]);
    }

    #[test]
    fn a_missing_short_or_altered_object_is_lost_not_replaced() {
        let session = lh_testkit::tempdir();
        let objects = Objects::open(session.path()).unwrap();
        let value = objects.put(b"exact", 64, Kind::Bytes).unwrap();
        let path = objects.path(&value.id);

        std::fs::write(&path, b"exacT").unwrap();
        objects.read(&value).unwrap();
        assert_eq!(objects.verify(&value).unwrap_err().name(), "ValueLost");

        std::fs::write(&path, b"exa").unwrap();
        assert_eq!(objects.read(&value).unwrap_err().name(), "ValueLost");
        assert_eq!(objects.verify(&value).unwrap_err().name(), "ValueLost");

        std::fs::remove_file(&path).unwrap();
        assert_eq!(objects.read(&value).unwrap_err().name(), "ValueLost");
    }
}
