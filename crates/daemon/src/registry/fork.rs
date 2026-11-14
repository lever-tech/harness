//! A session made again beside itself.
//!
//! The copy is a session a person began, whatever it is a copy of, and has
//! an id of its own and no name: a name tells two sessions apart, and the
//! one it was given to keeps it. It is made beside the sessions and moved
//! among them whole, so nothing ever finds half of one; and on a thread of
//! its own, so a long copy holds nobody's mail.
use super::{Host, Post, Registry, scan, unknown};
use crate::actor::{Mail, Sink};
use lh_core::error::Result;
use lh_host::{
    file,
    session::{copy, id},
};
use lh_session::machine::{Input, settings::SettingsChange};
use std::{fs, path::Path, sync::mpsc::Sender, thread};

/// How a copy that is not whole yet is named, beside the sessions.
const PART: &str = ".fork-";

impl<H: Host> Registry<H> {
    /// Copies the session `id`, with all beneath it, as it is now: see
    /// `copy`. The reply is the copy's id, after its brief went to the
    /// lists.
    pub(super) fn fork(&self, id: &str, mut reply: Sink<Result<String>>) {
        let found = id::find(&self.root, id).ok_or_else(|| unknown(id));
        let named = found.and_then(|from| Ok((from, id::new_id()?)));

        let (from, new) = match named {
            Ok(named) => named,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let (root, inbox) = (self.root.clone(), self.inbox.clone());

        thread::spawn(move || {
            let made = copied(&root, &from, &new, &inbox);

            let _ = reply.send(made.map(|()| new));
        });
    }
}

/// Removes what a daemon that died while it copied left beside the
/// sessions of `root`: half a copy, which nothing reads. Only the daemon
/// that owns the sessions copies, so at its start none is being made.
pub(super) fn sweep(root: &Path) {
    let beside = root.parent().and_then(|beside| fs::read_dir(beside).ok());

    for entry in beside.into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(PART) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Copies the directory `from` as the session `new` under `root`, reads
/// it for the lists, and has it lose the name it was copied with.
fn copied(root: &Path, from: &Path, new: &str, inbox: &Sender<Post>) -> Result<()> {
    let part = root.with_file_name(format!("{PART}{new}"));
    let made = copy::copy(from, &part).and_then(|()| file::move_dir(&part, &root.join(new)));

    if let Err(error) = made {
        let _ = fs::remove_dir_all(&part);

        return Err(error);
    }

    scan::session(root, new, inbox).readable()?;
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
