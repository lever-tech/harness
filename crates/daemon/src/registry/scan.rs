//! Cold inventory, suitable for a helper thread. Discovery never starts an actor.
use super::{Post, SEEN};
use crate::{actor::Report, log};
use lh_core::{
    error::{Error, Fact, Result},
    text,
};
use lh_host::{
    cancel::Flag,
    file::{self, Directory},
    session::id,
};
use lh_session::{record::Seq, roster::Brief};
use std::{
    fs,
    io::ErrorKind,
    path::Path,
    sync::{atomic::Ordering, mpsc::Sender},
};

/// Retained diagnostics, not a limit on the number of logs inspected.
pub const UNREADABLE_LIMIT: usize = 64;
const ERROR_LIMIT: usize = 512;

/// Why a session on the shelf that holds no record is named, not printed.
const EMPTY_LOG: &str = "its log holds no record lh can read";

#[derive(Debug)]
pub struct Scan {
    /// Readable logs successfully posted to the registry.
    pub found: usize,
    /// The first failures; names and messages are bounded.
    pub unreadable: Vec<(String, String)>,
    /// All failures, including those beyond the retained diagnostic limit.
    pub unreadable_count: usize,
    /// The receiver closed before discovery could finish.
    pub disconnected: bool,
    /// Discovery stopped early because its cancellation flag was raised.
    pub cancelled: bool,
    /// How many failures to keep: discovery keeps a bounded diagnostic
    /// budget, and a listing keeps every one so that it names each.
    keep: usize,
}

impl Default for Scan {
    fn default() -> Self {
        Self {
            found: 0,
            unreadable: Vec::new(),
            unreadable_count: 0,
            disconnected: false,
            cancelled: false,
            keep: UNREADABLE_LIMIT,
        }
    }
}

impl Scan {
    /// A scan that keeps every failure: a listing names each session it could
    /// not show, so it has no diagnostic budget to spend.
    fn every() -> Self {
        Self {
            keep: usize::MAX,
            ..Self::default()
        }
    }

    /// `Ok` when a log was read; else why the first one could not be.
    pub fn readable(self) -> Result<()> {
        if self.cancelled {
            return Err(Error::new("Cancelled"));
        }
        if self.found > 0 {
            return Ok(());
        }

        let why = self.unreadable.into_iter().next();
        let why = why.map_or_else(|| "it holds no log".into(), |(_, why)| why);

        Err(Error::new("SessionUnreadable").with(Fact::Reason(why)))
    }

    /// Counts every failure while retaining the diagnostics budget's worth.
    fn failed(&mut self, id: &str, error: impl std::fmt::Display) {
        self.unreadable_count += 1;
        if self.unreadable.len() < self.keep {
            let error = error.to_string();
            self.unreadable.push((
                text::prefix(id, 128).into(),
                text::prefix(&error, ERROR_LIMIT).into(),
            ));
        }
    }
}

/// Walks real session directories and posts cold reports; it starts no helper itself.
pub fn scan(root: &Path, inbox: &Sender<Post>) -> Scan {
    let mut scan = Scan::default();
    let mut take = posting(inbox);
    walk(root, "", None, &mut scan, &mut take);
    scan
}

/// What a listing of the shelf found: the sessions it can show, and the ones
/// it cannot, each named with the reason, so that nothing put away is dropped
/// without a word.
pub struct Shelf {
    /// The sessions that could be read, sorted by id.
    pub briefs: Vec<Brief>,
    /// The ids that could not, and why. A session whose log went away as the
    /// walk reached it is in neither: a restore racing the listing is not a
    /// failure.
    pub unreadable: Vec<(String, String)>,
}

/// Every session put away on the `shelf`, each as the list would show it: no
/// actor is started and nothing is written, so a listing says only what the
/// logs say. Sorted by id, so two listings say the same thing.
pub fn shelf(shelf: &Path, cancel: &Flag) -> Result<Shelf> {
    match fs::symlink_metadata(shelf) {
        // Nothing was ever put away, or what is there is no shelf of ours.
        Ok(meta) if meta.is_dir() => {}
        _ => {
            return Ok(Shelf {
                briefs: Vec::new(),
                unreadable: Vec::new(),
            });
        }
    }

    let mut scan = Scan::every();
    let mut briefs = Vec::new();
    let mut empty = Vec::new();
    let mut take = |id: &str, path: &Path, report: Report| {
        if report.saved {
            briefs.push(report.brief(id, seen(path)));
        } else {
            // A log with no record lh can read says nothing of its session,
            // and the list would print nothing true of it.
            empty.push((id.to_owned(), EMPTY_LOG.to_owned()));
        }
        true
    };
    walk(shelf, "", Some(cancel), &mut scan, &mut take);

    if scan.cancelled {
        return Err(Error::new("Cancelled"));
    }
    scan.unreadable.extend(empty);
    // A shelf that cannot be read at all is no listing, and no id names it.
    if let Some((_, why)) = scan.unreadable.iter().find(|(id, _)| id.is_empty()) {
        return Err(Error::new("SessionsNotListed").with(Fact::Reason(why.clone())));
    }
    briefs.sort_by(|one, other| one.id.cmp(&other.id));
    scan.unreadable.sort();

    Ok(Shelf {
        briefs,
        unreadable: scan.unreadable,
    })
}

/// The last `done` somebody saw, from the file beside the log in `directory`.
pub(super) fn seen(directory: &Path) -> Option<Seq> {
    let text = file::read(&directory.join(SEEN), 32).ok()?;

    text.trim().parse().ok()
}

/// Sends a cold report to the registry: `false` when it has closed.
fn posting(inbox: &Sender<Post>) -> impl FnMut(&str, &Path, Report) -> bool + '_ {
    move |id, _, report| {
        let post = Post::Report {
            id: id.into(),
            life: 0,
            report: Box::new(report),
        };

        inbox.send(post).is_ok()
    }
}

/// Reads the one session `id` that a person began, and all beneath it: what
/// `scan` does for a session that came after it.
pub fn session(root: &Path, id: &str, inbox: &Sender<Post>) -> Scan {
    session_opt(root, id, inbox, None)
}

/// Like [`session`], stopping early if `cancel` is raised.
pub fn session_until(root: &Path, id: &str, inbox: &Sender<Post>, cancel: &Flag) -> Scan {
    session_opt(root, id, inbox, Some(cancel))
}

fn session_opt(root: &Path, id: &str, inbox: &Sender<Post>, cancel: Option<&Flag>) -> Scan {
    let mut scan = Scan::default();
    if stopped(cancel) {
        scan.cancelled = true;
        return scan;
    }

    let path = root.join(id);
    let mut take = posting(inbox);
    if let Some(report) = read(&path, id, &mut scan) {
        if take(id, &path, report) {
            scan.found += 1;
        } else {
            scan.disconnected = true;
        }
    }
    if stopped(cancel) {
        scan.cancelled = true;
        return scan;
    }
    if !scan.disconnected {
        walk(&path.join("agents"), id, cancel, &mut scan, &mut take);
    }
    scan
}

fn stopped(cancel: Option<&Flag>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}

/// Streams each level; valid_id's 128-byte bound also bounds recursion depth.
/// What a log says goes to `take`, which says whether it was taken: a listing
/// keeps it, and discovery posts it to the registry.
fn walk(
    directory: &Path,
    parent: &str,
    cancel: Option<&Flag>,
    scan: &mut Scan,
    take: &mut dyn FnMut(&str, &Path, Report) -> bool,
) {
    if stopped(cancel) {
        scan.cancelled = true;
        return;
    }
    match fs::symlink_metadata(directory) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return,
        Err(error) if error.kind() == ErrorKind::NotFound && !parent.is_empty() => return,
        Err(error) => {
            scan.failed(parent, error);
            return;
        }
    }
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            scan.failed(parent, error);
            return;
        }
    };
    for entry in entries {
        if stopped(cancel) {
            scan.cancelled = true;
            return;
        }
        if scan.disconnected {
            return;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                scan.failed(parent, error);
                continue;
            }
        };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let id = if parent.is_empty() {
            name
        } else {
            format!("{parent}/{name}")
        };
        if !id::valid_id(&id) {
            continue;
        }
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => {}
            Ok(_) => continue,
            Err(error) => {
                scan.failed(&id, error);
                continue;
            }
        }
        let path = entry.path();
        if let Some(report) = read(&path, &id, scan) {
            if take(&id, &path, report) {
                scan.found += 1;
            } else {
                scan.disconnected = true;
            }
        }
        if stopped(cancel) {
            scan.cancelled = true;
            return;
        }
        if !scan.disconnected {
            walk(&path.join("agents"), &id, cancel, scan, take);
        }
    }
}

/// Reads only a regular log through the host's no-follow, private-file checks.
fn read(path: &Path, id: &str, scan: &mut Scan) -> Option<Report> {
    match fs::symlink_metadata(path.join(log::NAME)) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return None,
        Err(error) if error.kind() == ErrorKind::NotFound => return None,
        Err(error) => {
            scan.failed(id, error);
            return None;
        }
    }

    match Directory::open(path).and_then(|dir| Report::read(&dir)) {
        Ok(report) => Some(report),
        Err(error) => {
            scan.failed(id, error.report(false));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_session_scan_reports_cancelled_not_unreadable() {
        let dir = lh_testkit::tempdir();
        let (inbox, _rx) = std::sync::mpsc::channel();
        let cancel = Flag::new(true);

        let scan = session_until(dir.path(), "s1", &inbox, &cancel);
        assert!(scan.cancelled);
        assert_eq!(scan.readable().unwrap_err().name(), "Cancelled");
    }
}
