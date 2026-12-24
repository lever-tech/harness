//! A session made again beside itself.
//!
//! The copy is a session a person began, whatever it is a copy of, and has
//! an id of its own and no name: a name tells two sessions apart, and the
//! one it was given to keeps it. It is made beside the sessions and moved
//! among them whole, so nothing ever finds half of one; and as a filesystem
//! job off the registry thread, so a long copy holds nobody's mail.
use super::{Host, Post, Registry, archive, beside, scan};
use crate::actor::{Mail, Sink};
use lh_core::error::Result;
use lh_host::{
    cancel::Flag,
    file,
    session::{copy, id},
};
use lh_session::machine::{Input, settings::SettingsChange};
use std::{path::Path, sync::mpsc::Sender};

impl<H: Host> Registry<H> {
    /// Copies the session `id`, with all beneath it, as it is now: see
    /// `copy`. The reply is the copy's id, after its brief went to the
    /// lists.
    pub(super) fn fork(&mut self, id: &str, archived: bool, mut reply: Sink<Result<String>>) {
        let named = (|| -> Result<_> {
            let from = self.placed(id)?;
            let new = id::new_id()?;
            let slot = self.fs.reserve()?;

            Ok((from, new, slot))
        })();
        let (from, new, slot) = match named {
            Ok(named) => named,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };

        let (root, inbox) = (self.root.clone(), self.inbox.clone());
        let _ = slot.send(Box::new(move |cancel| {
            let made = copied(&root, &from, &new, archived, &inbox, cancel);
            super::respond(&inbox, move || {
                let _ = reply.send(made.map(|()| new));
            });
        }));
    }
}

/// Copies the directory `from` as the session `new` under `root`, reads
/// it for the lists, and has it lose the name it was copied with. The copy
/// is put away when `archived`, and otherwise is not, whatever `from` was:
/// the marker is set or removed before it is moved among the sessions.
pub(super) fn copied(
    root: &Path,
    from: &Path,
    new: &str,
    archived: bool,
    inbox: &Sender<Post>,
    cancel: &Flag,
) -> Result<()> {
    let part = beside::fork(root, new);
    let made = copy::copy(from, &part, cancel)
        .and_then(|()| set_marker(&part, archived))
        .and_then(|()| file::move_dir(&part, &root.join(new)));

    if let Err(error) = made {
        let _ = beside::remove(&part);

        return Err(error);
    }

    scan::session_until(root, new, inbox, cancel).readable()?;
    unname(new, inbox);
    let _ = inbox.send(Post::Mail {
        id: new.into(),
        // What the original goes on with, the copy does not do again.
        mail: Mail::Input(Input::Resume { on: false }),
    });

    Ok(())
}

/// Sets the marker of the copy at `home` to `archived`, so the copy is
/// put away or not as the person asked, not as what it was copied from.
fn set_marker(home: &Path, archived: bool) -> Result<()> {
    let marker = home.join(archive::MARKER);
    if archived {
        file::mark(&marker)
    } else {
        file::unmark(&marker)
    }
}

/// Tells the session `id` that it has no name, as a person would: its own
/// log says so, and only if it had one. It is the copy's first mail, so
/// whatever is sent to the copy finds it done.
fn unname(id: &str, inbox: &Sender<Post>) {
    let change = SettingsChange {
        name: Some(None),
        ..SettingsChange::default()
    };
    let input = Input::Settings {
        change: Box::new(change),
    };

    let _ = inbox.send(Post::Mail {
        id: id.into(),
        mail: Mail::Input(input),
    });
}
