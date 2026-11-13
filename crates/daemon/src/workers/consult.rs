//! One policy program under the host executor's existing deadline and limits.
use super::{Job, Settings};
use crate::actor::Handle;
use lh_core::{argv::Argv, error::Error};
use lh_host::{cancel::Flag, file::Directory, policy};
use lh_session::machine::{Input, Ruling};
use serde_json::Value;
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

/// Runs one program and reports exactly one ruling, including panic or spawn failure.
pub(super) fn start(
    settings: Arc<Settings>,
    call: String,
    program: Argv,
    mut input: Value,
    back: Handle,
) -> Option<Job<String>> {
    let cancel = Arc::new(Flag::new(false));
    let flag = cancel.clone();
    let completed = Arc::new(AtomicBool::new(false));
    let done = completed.clone();
    let id = call.clone();
    let reply = back.clone();
    let spawned = thread::Builder::new().name("policy".into()).spawn(move || {
        let ruling = catch_unwind(AssertUnwindSafe(|| {
            let objects = lh_host::objects::Objects::open(&settings.directory)?;
            if let Some(loads) = input.get_mut("loads").and_then(Value::as_array_mut) {
                for load in loads {
                    let value: lh_core::value::Ref = serde_json::from_value(load["value"].clone())?;
                    objects.verify(&value)?;
                    load["path"] = serde_json::to_value(objects.path(&value.id))?;
                }
            }
            let dir = Directory::open(&settings.directory)?;
            let ruled = policy::consult(
                &program,
                &input,
                (&dir, settings.config.variables.as_slice()),
                &flag,
                &settings.clock,
            )?;
            Ok(Ruling {
                action: ruled.action,
                why: ruled.why,
            })
        }))
        .unwrap_or_else(|_| Err(Error::new("WorkerPanicked")));
        done.store(true, Ordering::Release);
        reply.send(Input::Ruled { call: id, ruling });
    });
    match spawned {
        Ok(thread) => Some(Job {
            key: call,
            cancel,
            completed,
            thread,
        }),
        Err(error) => {
            back.send(Input::Ruled {
                call,
                ruling: Err(Error::from(error)),
            });
            None
        }
    }
}
