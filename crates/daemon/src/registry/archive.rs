//! Putting a session away, and bringing it back.
//!
//! The sessions are the directories under one root, and the list is what
//! is there. So a session is put away by moving its directory, with every
//! agent in it, to `archive` beside that root, and brought back by moving
//! it home. Nothing of it is changed either way, and lh keeps no other
//! record of it: a person may move the directories themselves, and an lh
//! that starts later finds what they left.
use super::{Host, Registry, scan, unknown};
use crate::actor::Mail;
use lh_core::error::{Error, Fact, Result};
use lh_host::{file, session::id};
use lh_session::protocol::Down;
use std::path::PathBuf;

/// The directory beside the sessions that holds those put away.
const ARCHIVE: &str = "archive";

/// Only a session a person began is put away or brought back: an agent
/// goes with it.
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

    /// Puts away the session `id`, with all beneath it. One in which
    /// anything runs stays: it is stopped first.
    pub(super) fn archive(&mut self, id: &str) -> Result<()> {
        root(id)?;
        let path = id::find(&self.root, id).ok_or_else(|| unknown(id))?;
        let name = path.file_name().ok_or_else(|| unknown(id))?;

        let beneath = format!("{id}/");
        let within = |other: &&String| *other == id || other.starts_with(&beneath);
        let mut tree: Vec<String> = (self.known.keys())
            .chain(self.live.keys())
            .filter(within)
            .cloned()
            .collect();
        tree.sort();
        tree.dedup();

        if tree.iter().any(|id| self.busy(id)) {
            return Err(Error::new("SessionRuns").with(Fact::Reason("stop it first".into())));
        }

        let shelf = self.shelf();
        file::create_dir(&shelf)?;
        file::move_dir(&path, &shelf.join(name))?;

        // Its actors hold the directory itself, wherever it is: they leave
        // it as it is, and nothing they still say is heard.
        for id in &tree {
            if let Some(entry) = self.live.remove(id) {
                let _ = entry.handle.mail(Mail::Close);
            }
            self.known.remove(id);
            self.rests.remove(id);
        }

        self.shelved.insert(id.to_owned());
        self.tell(&Down::Gone { sessions: tree });
        Ok(())
    }

    /// Whether `id` is a session put away since this start, or beneath one.
    pub(super) fn shelved(&self, id: &str) -> bool {
        let root = id.split('/').next().unwrap_or(id);

        self.shelved.contains(root)
    }

    /// Brings back the session `id` that was put away. The lists hear of
    /// it as of any session found: by its brief.
    pub(super) fn restore(&mut self, id: &str) -> Result<()> {
        root(id)?;
        if !id::valid_id(id) {
            return Err(unknown(id));
        }
        let path = id::find(&self.shelf(), id).ok_or_else(|| unknown(id))?;
        let name = path.file_name().ok_or_else(|| unknown(id))?;
        let name = name.to_str().ok_or_else(|| unknown(id))?;

        file::move_dir(&path, &self.root.join(name))?;
        self.shelved.remove(id);

        let read = scan::session(&self.root, name, &self.inbox);

        if read.found > 0 {
            return Ok(());
        }

        // It is home, and as unreadable there as it was when put away.
        let why = read.unreadable.into_iter().next();
        let why = why.map_or_else(|| "it holds no log".into(), |(_, why)| why);

        Err(Error::new("SessionUnreadable").with(Fact::Reason(why)))
    }
}
