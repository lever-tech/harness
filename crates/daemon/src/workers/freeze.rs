//! Outside files become durable values before a call reaches its gate.
use super::{Job, Settings};
use crate::actor::Handle;
use lh_core::{
    conversation::{listed, mounted},
    error::{Error, Fact, Result},
    grant::Grant,
    value::{Kind, Ref, VALUE_LIMIT},
};
use lh_host::{
    cancel::Flag,
    file::{self, Directory, Open},
    objects::Objects,
};
use lh_session::machine::{Input, Outside};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

/// A freeze has no cancellable process: a stop waits for its one reply.
pub(super) fn start(
    settings: Arc<Settings>,
    call: String,
    sources: Vec<Outside>,
    grant: Arc<Grant>,
    back: Handle,
) -> Option<Job<String>> {
    let completed = Arc::new(AtomicBool::new(false));
    let done = completed.clone();
    let id = call.clone();
    let reply = back.clone();
    let spawned = thread::Builder::new().name("freeze".into()).spawn(move || {
        let frozen = catch_unwind(AssertUnwindSafe(|| snapshot(&settings, sources, &grant)))
            .unwrap_or_else(|_| Err(Error::new("WorkerPanicked")))
            .map_err(|error| error.report(false));

        done.store(true, Ordering::Release);
        reply.send(Input::Frozen { call: id, frozen });
    });

    match spawned {
        Ok(thread) => Some(Job {
            key: call,
            cancel: Arc::new(Flag::new(false)),
            completed,
            thread,
        }),
        Err(error) => {
            back.send(Input::Frozen {
                call,
                frozen: Err(Error::from(error).report(false)),
            });
            None
        }
    }
}

fn snapshot(settings: &Settings, sources: Vec<Outside>, grant: &Grant) -> Result<Vec<Ref>> {
    let dir = Directory::open(&settings.directory)?;
    let objects = Objects::open(&settings.directory)?;

    let text = |text: String| objects.put(text.as_bytes(), VALUE_LIMIT, Kind::Bytes);

    sources
        .into_iter()
        .map(|source| {
            let (name, input) = match source {
                Outside::Listing(list) => return text(list),

                Outside::Attachment(name) => {
                    let input = dir.file(&name, Open::Read);
                    (name, input)
                }

                Outside::Mounted(name) => {
                    let found = mounted(&name).or_else(|| listed(&name));
                    let (mount_name, path) = found.ok_or(Error::new("UnknownMount"))?;
                    let root = settings
                        .config
                        .profile
                        .mounts
                        .get(mount_name)
                        .filter(|mount| !mount.private && grant.reads(mount_name))
                        .ok_or_else(|| {
                            Error::new("UnknownMount")
                                .with(Fact::Reason(format!("no mount is named {mount_name:?}")))
                        })?;

                    // A directory is read as the list of what is in it.
                    match file::listing(&root.dir, path.as_ref()) {
                        Ok(Some(list)) => return text(list),
                        Ok(None) => {}
                        Err(error) => return Err(unreadable(&name, error)),
                    }

                    let input = file::within(&root.dir, path.as_ref());
                    (name, input)
                }
            };

            let input = input.map_err(|error| unreadable(&name, error))?;
            let frozen = objects.snapshot(input, VALUE_LIMIT, Kind::Bytes);

            frozen.map_err(|error| unreadable(&name, error))
        })
        .collect()
}

fn unreadable(name: &str, error: Error) -> Error {
    error.with(Fact::Reason(format!("load {name:?} cannot be read")))
}
