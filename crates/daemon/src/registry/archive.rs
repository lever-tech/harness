//! Putting a session away, bringing it back, and deleting it.
//!
//! The sessions are the directories under one root, and the list is what
//! is there. So a session is put away by moving its directory, with every
//! agent in it, to `archive` beside that root, and brought back by moving
//! it home. Deletion also moves the directory out of the list first, then
//! removes it. Nothing of a session is changed on the way out, and lh keeps
//! no other record of it: a person may move the directories themselves, and
//! an lh that starts later finds what they left.
use super::{Host, Registry, beside, fs::FsJob, scan, unknown};
use crate::actor::{Mail, Sink};
use lh_core::error::{Error, Fact, Result};
use lh_host::{file, session::id};
use lh_session::protocol::{Down, WireError};
use std::{ffi::OsStr, path::PathBuf, sync::mpsc::Sender};

/// The directory beside the sessions that holds those put away.
const ARCHIVE: &str = "archive";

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
    fn shelf(&self) -> PathBuf {
        self.root.with_file_name(ARCHIVE)
    }

    /// Where the session `id` is, or why it is not in reach.
    pub(super) fn placed(&self, id: &str) -> Result<PathBuf> {
        self.locate(id).ok_or_else(|| self.away_or_unknown(id))
    }

    /// The error for a session `id` that is not in reach: one put away is
    /// named, with the way back, so that nothing acts on it until its
    /// directory is back; one that is nowhere is unknown. This is the one
    /// rule of every command that names a session.
    pub(super) fn away_or_unknown(&self, id: &str) -> Error {
        if id::find(&self.shelf(), id).is_some() {
            let why = "restore it first";

            return Error::new("SessionArchived").with(Fact::Reason(why.into()));
        }

        unknown(id)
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

    /// Takes a session out of the list: its actors are closed, what the
    /// owner knows of it is dropped, and it is kept out of later reports
    /// from a first look at the disk.
    fn forget(&mut self, root: &str, tree: &[String]) {
        for id in tree {
            if let Some(entry) = self.live.remove(id) {
                let _ = entry.handle.mail(Mail::Close);
            }
            self.known.remove(id);
            self.rests.remove(id);
        }

        self.away.insert(root.to_owned());
    }

    /// Puts away the session `id`, with all beneath it. One in which
    /// anything runs stays: it is stopped first.
    pub(super) fn archive(&mut self, id: &str) -> Result<()> {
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

        let shelf = self.shelf();
        file::create_dir(&shelf)?;
        file::move_dir(&path, &shelf.join(name))?;

        self.forget(name, &tree);
        self.tell(&Down::Gone { sessions: tree });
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

        self.forget(name, &tree);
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

    /// Whether `id` is a session put away or deleted since this start, or
    /// beneath one.
    pub(super) fn is_away(&self, id: &str) -> bool {
        let root = id.split('/').next().unwrap_or(id);

        self.away.contains(root)
    }

    /// Lists the sessions put away: one `Down::Archived` for each, then
    /// `Done`. The shelf is read off the registry thread and nothing of a
    /// session is started, so a listing says what its logs say and no more.
    pub(super) fn archived(&mut self, tag: u64, mut sink: Sink<Down>) {
        let shelf = self.shelf();

        let slot = match self.fs.reserve() {
            Ok(slot) => slot,
            Err(error) => {
                let error = WireError::from(&error);
                let _ = sink.send(Down::Failed { tag, error });
                return;
            }
        };

        let _ = slot.send(Box::new(move |cancel| {
            let listed = match scan::shelf(&shelf, cancel) {
                Ok(listed) => listed,
                Err(error) => {
                    let error = WireError::from(&error);
                    let _ = sink.send(Down::Failed { tag, error });
                    return;
                }
            };

            // A client that went away mid-list is told nothing more.
            let sent = listed
                .briefs
                .into_iter()
                .all(|brief| sink.send(Down::Archived { tag, brief }));
            if !sent {
                return;
            }
            // Each one it could not read is named, so that a listing never
            // says less than the shelf holds.
            for (id, why) in listed.unreadable {
                let error = WireError::new("SessionUnreadable", &why, None);
                if !sink.send(Down::Unreadable { tag, id, error }) {
                    return;
                }
            }
            // The names are bounded; the count says how many were left out.
            if listed.unnamed > 0
                && !sink.send(Down::Unnamed {
                    tag,
                    count: listed.unnamed as u64,
                })
            {
                return;
            }

            let _ = sink.send(Down::Done { tag });
        }));
    }

    /// Brings back the session `id` that was put away. The rename runs here;
    /// scanning the restored session is a filesystem job so it never blocks
    /// the registry thread.
    pub(super) fn restore(&mut self, id: &str, mut reply: Sink<Result<()>>) {
        let moved = (|| -> Result<(Sender<FsJob>, String)> {
            root(id)?;
            if !id::valid_id(id) {
                return Err(unknown(id));
            }
            let path = id::find(&self.shelf(), id).ok_or_else(|| unknown(id))?;
            let name = path
                .file_name()
                .and_then(OsStr::to_str)
                .ok_or_else(|| unknown(id))?
                .to_owned();

            let slot = self.fs.reserve()?;
            file::move_dir(&path, &self.root.join(&name))?;
            self.away.remove(&name);
            Ok((slot, name))
        })();

        let (slot, name) = match moved {
            Ok(moved) => moved,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };

        let (root, inbox) = (self.root.clone(), self.inbox.clone());
        let _ = slot.send(Box::new(move |cancel| {
            let done = scan::session_until(&root, &name, &inbox, cancel).readable();
            super::respond(&inbox, move || {
                let _ = reply.send(done);
            });
        }));
    }
}
