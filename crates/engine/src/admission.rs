//! Admission is a journal transaction on the engine's stack, also while an
//! effect waits. The mailbox contains uncommitted commands, never accepted work.
use crate::host::Host;
use lh_core::{
    error::{Error, Result},
    history::History,
    input::Key,
    record::{InputOrigin, Record},
};

pub struct Command {
    pub route: u64,
    pub key: Key,
    pub text: String,
    pub origin: InputOrigin,
    pub at_ms: u64,
}
pub struct Acknowledgement {
    pub route: u64,
    pub inputs: Vec<u64>,
}
/// A repeated request after reopening a readable failed Acked suffix still
/// needs a successful sync. A new acknowledgment checks/appends/applies once.
pub fn acknowledge(host: &mut dyn Host, command: &Acknowledgement) -> Result<()> {
    if command
        .inputs
        .iter()
        .all(|id| host.history().inputs.get(*id).is_none())
    {
        host.sync_acknowledgements()
    } else {
        host.append(Record::Acked {
            inputs: command.inputs.clone(),
        })
    }
}
/// Resolve idempotency before ephemeral admission guards. A deferred initial
/// acceptance is not published until its Started.inputs sync succeeds.
pub enum Prepared {
    Retry(u64),
    Fresh { input: u64, record: Box<Record> },
}
/// Shared by a normal run and its pre-creation credential wait. This makes no
/// mutation and never publishes acceptance; the caller still guards, appends
/// and synchronizes on the resident engine's thread.
pub fn prepare(history: &History, command: &Command) -> Result<Prepared> {
    if let Some(known) = history.inputs.retry(
        &command.key.client,
        command.key.id,
        &command.text,
        &command.origin,
    )? {
        return Ok(Prepared::Retry(known.input));
    }
    let input = history.inputs.next()?;
    Ok(Prepared::Fresh {
        input,
        record: Box::new(Record::Accepted {
            input,
            client: command.key.client.clone(),
            id: command.key.id,
            text: command.text.clone(),
            origin: command.origin.clone(),
            at_ms: command.at_ms,
        }),
    })
}
pub fn accept(host: &mut dyn Host, command: &Command, defer: bool) -> Result<u64> {
    // A failed Started sync can leave a flush-only Accepted in the fold.
    // Refuse instead of mistaking that readable identity for a durable retry.
    if host.failed() {
        return Err(Error::new("LogFailed"));
    }
    match prepare(host.history(), command)? {
        Prepared::Retry(input) => Ok(input),
        Prepared::Fresh { input, record } => {
            host.admission_guard(command.route)?;
            host.append_accept(*record, defer)?;
            Ok(input)
        }
    }
}
/// What every effect wait services on the engine's stack: acknowledgments,
/// admissions, then reads.
pub fn service(host: &mut dyn Host) {
    for command in host.acknowledgements() {
        let result = acknowledge(host, &command);
        host.acknowledged(command.route, result);
    }
    // Hosts drain a bounded batch; raw bytes and control have independent lanes.
    for command in host.admissions() {
        let next = host.history().inputs.next().ok();
        let result = accept(host, &command, false);
        let fresh = result
            .as_ref()
            .ok()
            .copied()
            .is_some_and(|input| Some(input) == next);
        host.receipt(command.route, result, fresh);
    }
    host.service_reads();
}
