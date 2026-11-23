//! One policy program under the host executor's existing deadline and limits.
use super::{Job, Settings};
use crate::actor::Handle;
use lh_core::argv::Argv;
use lh_host::{cancel::Flag, file::Directory, policy};
use lh_session::machine::{Input, Ruling};
use serde_json::Value;
use std::sync::Arc;

/// Runs one program and reports exactly one ruling, including panic or spawn failure.
pub(super) fn start(
    settings: Arc<Settings>,
    call: String,
    program: Argv,
    mut input: Value,
    back: Handle,
) -> Option<Job<String>> {
    super::spawn_job(
        "policy",
        call,
        back,
        move |id, flag, _| {
            let ruling = perform(&settings, &program, &mut input, flag);
            Input::Ruled { call: id, ruling }
        },
        |call, error| Input::Ruled {
            call,
            ruling: Err(error),
        },
    )
}

fn perform(
    settings: &Settings,
    program: &Argv,
    input: &mut Value,
    flag: &Flag,
) -> lh_core::error::Result<Ruling> {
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
        program,
        input,
        (&dir, settings.config.variables.as_slice()),
        flag,
        &settings.clock,
    )?;
    Ok(Ruling {
        action: ruled.action,
        why: ruled.why,
    })
}
