//! A session made again beside itself.
//!
//! The copy is a session a person began, whatever it is a copy of, and has
//! an id of its own and no name: a name tells two sessions apart, and the
//! one it was given to keeps it. It is made beside the sessions and moved
//! among them whole, so nothing ever finds half of one; and on the registry's
//! tracked FS worker, so a long copy holds nobody's mail.
use super::{Host, Post, Registry, beside, fs::FsJob, scan, unknown};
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
    pub(super) fn fork(&mut self, id: &str, mut reply: Sink<Result<String>>) {
        let found = self.locate(id).ok_or_else(|| unknown(id));
        let named = found.and_then(|from| Ok((from, id::new_id()?)));

        let (from, new) = match named {
            Ok(named) => named,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };

        let job = FsJob::Fork {
            root: self.root.clone(),
            from,
            new,
            inbox: self.inbox.clone(),
            reply,
        };
        self.fs.submit(job);
    }
}

/// Copies the directory `from` as the session `new` under `root`, reads
/// it for the lists, and has it lose the name it was copied with.
pub(super) fn copied(
    root: &Path,
    from: &Path,
    new: &str,
    inbox: &Sender<Post>,
    cancel: &Flag,
) -> Result<()> {
    let part = beside::fork(root, new);
    let made =
        copy::copy(from, &part, cancel).and_then(|()| file::move_dir(&part, &root.join(new)));

    if let Err(error) = made {
        let _ = beside::remove(&part);

        return Err(error);
    }

    scan::session_until(root, new, inbox, cancel).readable()?;
    unname(new, inbox);

    Ok(())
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
        client: String::new(),
        key: 0,
        change: Box::new(change),
    };

    let _ = inbox.send(Post::Mail {
        id: id.into(),
        mail: Mail::Input(input),
    });
}
