//! Putting a session away, bringing it back, and deleting it.
//!
//! Every session is a directory under the one root. A session put away is
//! one whose root directory holds an empty file, `archived`: nothing moves,
//! so it stays reachable and runs as it did. Putting it away writes that
//! file and bringing it back removes it, and the lists are told of every
//! session beneath it. Deletion moves the directory out of the list first,
//! then removes it.
use super::{Host, Registry, beside, unknown};
use crate::actor::{Mail, Sink};
use lh_core::error::{Error, Fact, Result};
use lh_host::file;
use lh_host::session::id;
use lh_session::protocol::Down;
use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

/// The empty file in a root's directory that marks the session put away.
pub const MARKER: &str = "archived";

/// Only a session a person began is put away, brought back, or deleted:
/// an agent goes with it.
fn root(id: &str) -> Result<()> {
    if id.contains('/') {
        let why = "an agent goes with the session that began it";

        return Err(Error::new("NotARootSession").with(Fact::Reason(why.into())));
    }
    Ok(())
}

impl<H: Host> Registry<H> {
    /// Where the session `id` is, or why it is not in reach.
    pub(super) fn placed(&self, id: &str) -> Result<PathBuf> {
        self.locate(id).ok_or_else(|| unknown(id))
    }

    /// The session `root` and every session beneath it that the owner
    /// knows, root first and sorted.
    fn tree(&self, root: &str) -> Vec<String> {
        let beneath = format!("{root}/");
        let within = |other: &&String| *other == root || other.starts_with(&beneath);
        let mut tree = vec![root.to_owned()];

        tree.extend(
            self.known
                .keys()
                .chain(self.live.keys())
                .filter(within)
                .cloned(),
        );
        tree.sort();
        tree.dedup();
        tree
    }

    /// Takes a session out of the list: its actors are closed, and what the
    /// owner knows of it is dropped.
    fn forget(&mut self, tree: &[String]) {
        for id in tree {
            if let Some(entry) = self.live.remove(id) {
                let _ = entry.handle.mail(Mail::Close);
            }
            self.known.remove(id);
            self.rests.remove(id);
        }
    }

    /// Puts away the session `id`, with all beneath it. Only the marker is
    /// written: nothing moves, and nothing stops, so a session in which
    /// something runs goes on as it did.
    pub(super) fn archive(&mut self, id: &str) -> Result<()> {
        self.mark_root(id, true)
    }

    /// Brings back the session `id` that was put away: the marker is
    /// removed, and the lists are told the sessions are back.
    pub(super) fn restore(&mut self, id: &str) -> Result<()> {
        self.mark_root(id, false)
    }

    /// Writes or removes the marker of the root `id`, then tells every list
    /// the briefs of its tree that the owner knows, each with its new flag.
    fn mark_root(&mut self, id: &str, archived: bool) -> Result<()> {
        root(id)?;
        let path = self.placed(id)?;
        let name = path
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| unknown(id))?
            .to_owned();

        let marker = path.join(MARKER);
        if archived {
            file::mark(&marker)?;
        } else {
            file::unmark(&marker)?;
        }

        for session in self.tree(&name) {
            let Some(known) = self.known.get_mut(&session) else {
                continue;
            };
            known.brief.archived = archived;
            let brief = known.brief.clone();
            self.publish(&brief);
        }
        Ok(())
    }

    /// Deletes the session `id`, with all beneath it. One in which anything
    /// runs stays: it is stopped first. The directory leaves the list by a
    /// rename; a filesystem job removes it and answers `reply`.
    pub(super) fn delete(&mut self, id: &str, mut reply: Sink<Result<()>>) {
        let taken = self
            .fs
            .reserve()
            .and_then(|slot| Ok((slot, self.take_out(id)?)));

        match taken {
            Ok((slot, trash)) => {
                let _ = slot.send(Box::new(move |_| {
                    let why = "the rest is removed at the next start";
                    let done = beside::remove(&trash)
                        .map_err(|error| error.with(Fact::Reason(why.into())));
                    let _ = reply.send(done);
                }));
            }
            Err(error) => {
                let _ = reply.send(Err(error));
            }
        }
    }

    /// Moves the session `id` out of the list, then tells every list.
    fn take_out(&mut self, id: &str) -> Result<PathBuf> {
        root(id)?;
        let path = self.placed(id)?;
        let name = path
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| unknown(id))?;
        let tree = self.tree(name);

        if let Some(error) = self.still_running(&tree) {
            return Err(error);
        }

        let trash = beside::delete(&self.root)?;
        file::move_dir(&path, &trash)?;

        self.forget(&tree);
        self.tell(&Down::Deleted { sessions: tree });
        Ok(trash)
    }

    /// What keeps `tree` where it is: its first session in which something
    /// runs, named, so a person knows which one to stop.
    fn still_running(&self, tree: &[String]) -> Option<Error> {
        let running = tree.iter().find(|id| self.busy(id))?;
        let why = format!("{running} is running; stop it first");

        Some(Error::new("SessionRuns").with(Fact::Reason(why)))
    }
}

/// Most entries one start reads in the old `archive/`, junk included. The
/// rest stay there, and the next start looks at them again.
pub const MIGRATE_LIMIT: usize = 10_000;

/// What [`migrate`] did with the old `archive/` directory.
#[derive(Debug, Default)]
pub struct Migration {
    /// Roots moved into `sessions/`, each now marked as put away.
    pub moved: usize,
    /// Entries left in `archive/`, each named with why: a root that could
    /// not move, and any entry that is not a root (a name that is not UTF-8,
    /// a file, or an id that is not valid).
    pub left: Vec<(String, String)>,
    /// Whether the limit ran out before every entry was examined.
    pub capped: bool,
    /// Why `archive/` could not be read or removed, if it could not.
    pub failed: Option<String>,
}

/// Moves each root an older daemon put away in `archive/` into `sessions/`,
/// marked as put away. A root whose id `sessions/` already holds stays where
/// it is, named in the result. Running it again is safe: a root already
/// marked is marked again without harm.
pub fn migrate(archive: &Path, sessions: &Path) -> Migration {
    let mut migration = Migration::default();
    match fs::symlink_metadata(archive) {
        Ok(meta) if meta.is_dir() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return migration,
        Ok(_) => {
            migration.failed = Some("it is not a directory".into());
            return migration;
        }
        Err(error) => {
            migration.failed = Some(error.to_string());
            return migration;
        }
    }
    let entries = match fs::read_dir(archive) {
        Ok(entries) => entries,
        Err(error) => {
            migration.failed = Some(error.to_string());
            return migration;
        }
    };
    for (read, entry) in entries.enumerate() {
        if read == MIGRATE_LIMIT {
            migration.capped = true;
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                migration.failed.get_or_insert(error.to_string());
                continue;
            }
        };
        let Ok(name) = entry.file_name().into_string() else {
            let name = entry.file_name().to_string_lossy().into_owned();
            migration
                .left
                .push((name, "its name is not UTF-8, so it stays".into()));
            continue;
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            migration
                .left
                .push((name, "it is not a directory, so it stays".into()));
            continue;
        }
        if !id::valid_id(&name) {
            migration
                .left
                .push((name, "it is not a valid session id, so it stays".into()));
            continue;
        }
        let source = entry.path();
        let target = sessions.join(&name);
        if fs::symlink_metadata(&target).is_ok() {
            let why = "sessions/ already holds an entry of this name";
            migration.left.push((name, why.into()));
            continue;
        }
        let moved =
            file::mark(&source.join(MARKER)).and_then(|()| file::move_dir(&source, &target));
        match moved {
            Ok(()) => migration.moved += 1,
            Err(error) => migration.left.push((name, error.to_string())),
        }
    }

    let empty = fs::read_dir(archive).is_ok_and(|mut rest| rest.next().is_none());
    if empty && let Err(error) = fs::remove_dir(archive) {
        migration.failed = Some(error.to_string());
    }
    migration
}
