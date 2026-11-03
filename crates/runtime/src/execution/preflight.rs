//! Before the first session exists, a refused key leaves no empty session. Another
//! prompt arriving during that wait may itself justify creation: its Accepted sync
//! precedes its receipt, without accepting the original draft. The credential worker
//! never owns the fold or journal, even here.
use super::{Connection, effects, frame, host};
use lh_core::{
    error::{Error, Result},
    history::History,
    record::Header,
};
use lh_engine::admission::{self, Prepared};
use lh_host::{
    cancel::Flag,
    clock::Clock,
    config::Config,
    session::{
        Writer,
        journal::{Fence, Journal, Sync},
    },
};
use std::{
    path::Path,
    sync::{Arc, atomic::Ordering},
};

#[allow(clippy::too_many_arguments)]
pub(super) fn credential<'scope>(
    cfg: &Config,
    path: &Path,
    journal: &mut Option<Journal>,
    history: &mut History,
    mut mailbox: Option<&mut crate::Mailbox>,
    connection: Arc<Connection>,
    flag: &'scope Flag,
    clock: &Clock,
    effects: &effects::Effects<'scope>,
) -> Result<(Option<String>, Option<u64>)> {
    // This seam runs only for an absent session with no journal, so a previous failed or replaced
    // session's fold is not this new log's ledger.
    *history = History::default();
    let _cancel = effects::CancelOnUnwind(flag);
    let wake = mailbox.as_ref().map(|mailbox| mailbox.effect_wake());
    let settings = cfg.clone();
    let time = clock.clone();
    let pending = effects.task(
        move || connection.credential(&settings, false, flag, &time),
        wake,
    )?;
    let mut advanced = None;
    let mut invalidated: Option<Error> = None;
    loop {
        if let Some(mailbox) = mailbox.as_mut() {
            // This new log has offered no recovery yet, so stale cursors are drained with an error
            // rather than acknowledging a prior file or busy-spinning.
            for command in mailbox.acknowledgements() {
                let end = journal.as_ref().map_or(0, |journal| journal.durable_end());
                mailbox.acknowledged(command.route, Err(Error::new("RuntimeCursor")), end);
            }
            for command in mailbox.admissions() {
                let next = history.inputs.next().ok();
                let result = (|| {
                    if journal.as_ref().is_some_and(|journal| journal.failed) {
                        return Err(Error::new("LogFailed"));
                    }
                    if let Some(error) = &invalidated {
                        return Err(error.clone());
                    }
                    match admission::prepare(history, &command)? {
                        Prepared::Retry(input) => Ok(input),
                        Prepared::Fresh { input, record } => {
                            mailbox.admission_guard(command.route)?;
                            if journal.is_none() {
                                let (mut writer, created) =
                                    host::load(journal, history, path, true, flag)?;
                                if !created {
                                    let error = Error::new("SessionChanged");
                                    invalidated = Some(error.clone());
                                    flag.store(true, Ordering::Release);
                                    return Err(error);
                                }
                                writer.start(
                                    Header {
                                        shell: super::new_shell(cfg)?,
                                        created_ms: clock.wall_ms(),
                                    },
                                    frame(cfg, &[]),
                                )?;
                            }
                            let mut writer = Writer {
                                journal: journal.as_mut().expect("created for admission"),
                                history,
                            };
                            writer.append_with(*record, Sync::Fence(Fence::Accepted))?;
                            advanced = Some(writer.bytes());
                            Ok(input)
                        }
                    }
                })();
                if journal.as_ref().is_some_and(|journal| journal.failed) {
                    mailbox.log_failed();
                    // Stop the native key program here, but still await its cleanup.
                    flag.store(true, Ordering::Release);
                }
                let fresh = result
                    .as_ref()
                    .ok()
                    .is_some_and(|input| Some(*input) == next);
                let end = journal.as_ref().map(|journal| journal.durable_end());
                let projected = result
                    .as_ref()
                    .ok()
                    .and_then(|input| history.inputs.get(*input));
                mailbox.receipt(command.route, result, end, fresh, projected);
            }
            // Reads share this stack even before creation: a query cannot create a session, and
            // cannot leave effect_wait spinning on its queue.
            let end = if let Some(error) = &invalidated {
                Err(error.clone())
            } else {
                journal.as_ref().map_or(Ok(0), Journal::projection_end)
            };
            let durable = journal.as_ref().map_or(0, Journal::durable_end);
            mailbox.service_reads(history, end, durable);
            mailbox.effect_observe();
        }
        if let Some(result) = pending.poll() {
            if let Some(error) = invalidated {
                return Err(error);
            }
            return result.and_then(|result| result).map(|key| (key, advanced));
        }
        if let Some(mailbox) = mailbox.as_ref() {
            mailbox.effect_wait();
        } else {
            pending.wait();
        }
    }
}
