//! A session made again: its directory, with every agent's beneath it,
//! copied to where nothing is.
//!
//! A session is its directory, so a copy of the files is a copy of the
//! session, and shares nothing with it. The one copied may be at work. Its
//! log is copied before the values, and a value is whole before a record
//! names it, so the copy holds every value its log names: it is the
//! session as its owner would have left it by dying at that moment, and
//! it opens as such a one does.
use crate::{
    cancel::Flag,
    error::PathLabel,
    file::{self, Directory, Open},
};
use lh_core::error::{Error, Result};
use std::{
    fs,
    io::{self, Read, Write},
    path::Path,
    sync::atomic::Ordering,
};

const CHUNK: usize = 64 * 1024;

fn is_cache(name: &str) -> bool {
    name == ".brief" || (name.starts_with(".brief-") && name.ends_with(".tmp"))
}

fn cancelled(cancel: &Flag) -> Result<()> {
    if cancel.load(Ordering::Acquire) {
        return Err(Error::new("Cancelled"));
    }
    Ok(())
}

/// Copies the directory `from` as `to`, which is not there: its files
/// first, then the directories in it, each the same way. Nothing is
/// followed out of it: what is neither a file nor a directory is left out,
/// and so is a file that left while this looked, an unfinished write's.
///
/// Checks `cancel` between entries and chunks so a shutdown does not wait
/// for a large copy to finish.
pub fn copy(from: &Path, to: &Path, cancel: &Flag) -> Result<()> {
    cancelled(cancel)?;
    let source = Directory::open(from)?;
    let made = Directory::create(to)?;
    let mut below = Vec::new();

    for name in source.entries()? {
        cancelled(cancel)?;
        if is_cache(&name) {
            continue;
        }
        let path = from.join(&name);

        match fs::symlink_metadata(&path) {
            Ok(found) if found.is_dir() => below.push(name),
            Ok(found) if found.is_file() => one(&source, &made, &name, cancel)?,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(Error::from(error).path(&path)),
        }
    }

    for name in below {
        copy(&from.join(&name), &to.join(&name), cancel)?;
    }

    cancelled(cancel)?;
    made.sync()
}

/// Copies the file `name` of `from` into `to`, as private as it was.
///
/// Uses copy-on-write cloning (`fclonefileat` on macOS, `FICLONE` on Linux)
/// when the filesystem supports it, falling back to chunked copying with `fsync`.
fn one(from: &Directory, to: &Directory, name: &str, cancel: &Flag) -> Result<()> {
    cancelled(cancel)?;
    let Some(mut source) = file::missing(from.file(name, Open::Read))? else {
        return Ok(());
    };

    #[cfg(target_os = "macos")]
    if to.clone_from(&source, name).is_ok() {
        return Ok(());
    }

    let mut copy = to.file(name, Open::New)?;

    #[cfg(target_os = "linux")]
    let cloned = try_ficlone(&source, &copy);
    #[cfg(not(target_os = "linux"))]
    let cloned = false;

    if !cloned {
        copy_chunks(&mut source, &mut copy, cancel)?;
    }
    file::sync(&copy)?;

    Ok(())
}

fn copy_chunks(source: &mut impl Read, dest: &mut impl Write, cancel: &Flag) -> Result<()> {
    let mut buffer = [0u8; CHUNK];
    loop {
        cancelled(cancel)?;
        let read = source.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        dest.write_all(&buffer[..read])?;
    }
}

#[cfg(target_os = "linux")]
fn try_ficlone(source: &fs::File, copy: &fs::File) -> bool {
    use std::os::fd::AsRawFd;

    // SAFETY: `copy` and `source` are live owned file descriptors; `FICLONE`
    // takes the source descriptor as a value argument and reads no pointer.
    unsafe { libc::ioctl(copy.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, symlink};

    #[test]
    fn a_directory_is_copied_whole_and_private_and_no_link_is_followed() {
        let dir = lh_testkit::tempdir();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        let cancel = Flag::new(false);

        file::create_dir(&from.join("agents/review/objects")).unwrap();
        file::create_dir(&from.join("objects")).unwrap();
        file::create_file(&from.join("log.jsonl"), b"{}\n").unwrap();
        file::create_file(&from.join("objects/ab"), &[7; 100_000]).unwrap();
        file::create_file(&from.join("agents/review/log.jsonl"), b"[]\n").unwrap();
        file::create_file(&dir.path().join("secret"), b"no").unwrap();
        symlink(dir.path().join("secret"), from.join("link")).unwrap();
        symlink(dir.path(), from.join("out")).unwrap();

        copy(&from, &to, &cancel).unwrap();

        let read = |path: &str| fs::read(to.join(path)).unwrap();
        assert_eq!(read("log.jsonl"), b"{}\n");
        assert_eq!(read("objects/ab"), [7; 100_000]);
        assert_eq!(read("agents/review/log.jsonl"), b"[]\n");
        assert!(to.join("agents/review/objects").is_dir());
        assert!(fs::symlink_metadata(to.join("link")).is_err());
        assert!(fs::symlink_metadata(to.join("out")).is_err());

        // The copy is its own: nothing of it is the other's file.
        let file = fs::metadata(to.join("objects/ab")).unwrap();
        let other = fs::metadata(from.join("objects/ab")).unwrap();
        assert_eq!((file.mode() & 0o7777, file.nlink()), (0o600, 1));
        assert_ne!(file.ino(), other.ino());
        assert_eq!(fs::metadata(&to).unwrap().mode() & 0o7777, 0o700);

        // Nothing is copied over what is there.
        assert!(copy(&from, &to, &cancel).is_err());
    }

    #[test]
    fn copy_stops_when_cancelled() {
        let dir = lh_testkit::tempdir();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        file::create_dir(&from).unwrap();
        file::create_file(&from.join("log.jsonl"), b"{}\n").unwrap();

        let cancel = Flag::new(true);
        let error = copy(&from, &to, &cancel).unwrap_err();
        assert_eq!(error.name(), "Cancelled");
        assert!(!to.exists());
    }

    #[test]
    fn copy_skips_disposable_brief_cache_even_with_unsafe_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = lh_testkit::tempdir();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        let cancel = Flag::new(false);

        file::create_dir(&from).unwrap();
        file::create_file(&from.join("log.jsonl"), b"{}\n").unwrap();
        fs::write(from.join(".brief"), b"tampered").unwrap();
        fs::set_permissions(from.join(".brief"), fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(from.join(".brief-abc.tmp"), b"temp").unwrap();
        fs::set_permissions(
            from.join(".brief-abc.tmp"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();

        copy(&from, &to, &cancel).unwrap();
        assert_eq!(fs::read(to.join("log.jsonl")).unwrap(), b"{}\n");
        assert!(!to.join(".brief").exists());
        assert!(!to.join(".brief-abc.tmp").exists());
    }
}
