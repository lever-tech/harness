//! The session's one long-lived execution thread. Idle operations and runs share the
//! same native host; no transport or maintenance thread borrows it.
use super::{NativeHost, Run, Session, lock};
use crate::execution::Task;
use lh_core::{
    error::{Error, Result},
    trace::Origin,
};
use lh_host::config::Config;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc::{self, SyncSender},
};

type SettingsReply = SyncSender<Result<(bool, Option<(u64, u64)>)>>;

pub(super) enum Operation {
    #[cfg(any(test, feature = "testing"))]
    Fixture {
        records: Vec<lh_core::record::Record>,
        reply: SyncSender<Result<(u64, u64)>>,
    },
    Run {
        cfg: Box<Config>,
        task: Task,
        name: Option<String>,
        run: Run,
        interactive: bool,
        origin: Option<Origin>,
    },
    Settings(SettingsReply),
    Edit {
        edit: lh_host::client::Edit,
        reply: SyncSender<Result<(u64, u64)>>,
    },
    Reframe {
        change: Box<lh_host::client::Reframe>,
        reply: SyncSender<Result<Option<(u64, u64)>>>,
    },
    Rewind {
        seen: u64,
        count: usize,
        reply: SyncSender<Result<(u64, u64, String)>>,
    },
    Maintain,
    RetireJournal,
    Service,
    Recover(SyncSender<Result<()>>),
    #[cfg(test)]
    Inspect(SyncSender<Facts>),
}
#[cfg(test)]
pub(super) struct Facts {
    pub(crate) writer: bool,
    pub(crate) thread: std::thread::ThreadId,
    pub(crate) writing_thread: Option<std::thread::ThreadId>,
    pub(crate) writer_changed: bool,
    pub(crate) loaded_bytes: u64,
}
pub(super) struct Resident {
    send: SyncSender<Operation>,
    pending: Arc<AtomicUsize>,
    maintenance: Arc<AtomicBool>,
    service: Arc<AtomicBool>,
}
impl Session {
    pub(super) fn resident_pending(&self) -> bool {
        lock(&self.resident)
            .as_ref()
            .is_some_and(|r| r.pending.load(Ordering::Acquire) != 0)
    }
    /// A concrete rejected-send fixture: keeping the receiver makes the send full, dropping
    /// it makes the send disconnected, with no production fault flag.
    #[cfg(test)]
    pub(super) fn unserviced_resident(&self) -> mpsc::Receiver<Operation> {
        let (send, receive) = mpsc::sync_channel(0);
        let mut slot = lock(&self.resident);
        assert!(
            slot.is_none(),
            "fixture must not replace a running resident"
        );
        *slot = Some(Resident {
            send,
            pending: Arc::new(AtomicUsize::new(0)),
            maintenance: Arc::new(AtomicBool::new(false)),
            service: Arc::new(AtomicBool::new(false)),
        });
        receive
    }
    pub(super) fn dispatch(&self, operation: Operation) -> Result<()> {
        let mut slot = lock(&self.resident);
        if slot.is_none() {
            let (send, receive) = mpsc::sync_channel(64);
            let pending = Arc::new(AtomicUsize::new(0));
            let maintenance = Arc::new(AtomicBool::new(false));
            let service = Arc::new(AtomicBool::new(false));
            let serviced = service.clone();
            let remaining = pending.clone();
            let maintained = maintenance.clone();
            let owner = self.own.clone();
            let lane = self.warming.clone();
            let writer = self.writer.clone();
            std::thread::Builder::new()
                .name("session".into())
                .spawn(move || {
                    let mut host = NativeHost::new(lane, writer);
                    while let Ok(operation) = receive.recv() {
                        let Some(owner) = owner.upgrade() else {
                            break;
                        };
                        #[cfg(test)]
                        let mut inspected = None;
                        let readonly_service =
                            matches!(&operation, Operation::Service | Operation::Recover(_));
                        // Inspection is a completion barrier, not a public change.
                        #[cfg(test)]
                        let readonly_service =
                            readonly_service || matches!(&operation, Operation::Inspect(_));
                        match operation {
                            #[cfg(any(test, feature = "testing"))]
                            Operation::Fixture { records, reply } => {
                                let result = (|| {
                                    let (start, end, written) = {
                                        let mut writer = host.writer(
                                            &owner.path,
                                            &lh_host::cancel::Flag::new(false),
                                        )?;
                                        let start = writer.bytes();
                                        let mut written = Vec::new();
                                        for record in records {
                                            writer.append(record.clone())?;
                                            written.push((record, writer.bytes()));
                                        }
                                        let end = writer.bytes();
                                        (start, end, written)
                                    };
                                    let mut state = lock(&owner.state);
                                    for (record, end) in written {
                                        state.event(lh_core::event::Event::Record(record), end)?;
                                    }
                                    Ok((start, end))
                                })();
                                host.release();
                                let _ = reply.try_send(result);
                            }
                            Operation::Run {
                                cfg,
                                task,
                                name,
                                run,
                                interactive,
                                origin,
                            } => owner.work(*cfg, task, name, run, interactive, origin, &mut host),
                            Operation::Rewind { seen, count, reply } => {
                                let result = owner.rewind_on(&mut host, seen, count);
                                let _ = reply.try_send(result);
                            }
                            Operation::Edit { edit, reply } => {
                                let result = owner.edit_on(&mut host, edit);
                                let _ = reply.try_send(result);
                            }
                            Operation::Reframe { change, reply } => {
                                let result = owner.reframe_on(&mut host, *change);
                                let _ = reply.try_send(result);
                            }
                            Operation::Settings(reply) => {
                                let result = owner.apply_settings_on(&mut host);
                                let _ = reply.try_send(result);
                            }
                            Operation::RetireJournal => {
                                // A lookup, an attachment or a newly queued operation can cancel
                                // eviction, so the journal never closes under accepted work.
                                let close = {
                                    let state = lock(&owner.state);
                                    (state.shutting_down || state.views.is_empty())
                                        && state.busy.is_none()
                                };
                                if close && remaining.load(Ordering::Acquire) == 1 {
                                    host.retire();
                                }
                            }
                            Operation::Maintain => {
                                owner.idle_warming(&mut host);
                                let _ = owner.apply_settings_on(&mut host);
                                maintained.store(false, Ordering::Release);
                            }
                            Operation::Service => {
                                owner.service_on(&mut host);
                                serviced.store(false, Ordering::Release);
                                let pending = {
                                    let state = lock(&owner.state);
                                    !state.acknowledgements.queued.is_empty()
                                        || !state.reads.is_empty()
                                };
                                if pending {
                                    let _ = owner.dispatch(Operation::Service);
                                }
                            }
                            Operation::Recover(reply) => {
                                let result = owner.recover_on(&mut host);
                                let _ = reply.try_send(result);
                            }
                            #[cfg(test)]
                            Operation::Inspect(reply) => {
                                let (writing_thread, writer_changed) = host
                                    .journal
                                    .as_ref()
                                    .map_or((None, false), |j| j.writer_thread());
                                inspected = Some((
                                    reply,
                                    Facts {
                                        writer: host.journal.is_some(),
                                        thread: std::thread::current().id(),
                                        writing_thread,
                                        writer_changed,
                                        loaded_bytes: host
                                            .journal
                                            .as_ref()
                                            .map_or(0, |j| j.loaded_bytes()),
                                    },
                                ));
                            }
                        }
                        remaining.fetch_sub(1, Ordering::AcqRel);
                        if readonly_service {
                            owner.signal.nudge();
                        } else {
                            owner.signal.bump();
                        }
                        #[cfg(test)]
                        if let Some((reply, facts)) = inspected {
                            let _ = reply.try_send(facts);
                        }
                    }
                })?;
            *slot = Some(Resident {
                send,
                pending,
                maintenance,
                service,
            });
        }
        let resident = slot.as_ref().expect("resident initialized");
        if matches!(&operation, Operation::Maintain)
            && resident.maintenance.swap(true, Ordering::AcqRel)
        {
            return Ok(());
        }
        if matches!(&operation, Operation::Service) && resident.service.swap(true, Ordering::AcqRel)
        {
            return Ok(());
        }
        resident.pending.fetch_add(1, Ordering::AcqRel);
        let service = matches!(&operation, Operation::Service);
        if resident.send.try_send(operation).is_err() {
            if service {
                resident.service.store(false, Ordering::Release);
            }
            resident.pending.fetch_sub(1, Ordering::AcqRel);
            return Err(Error::new("RuntimeCommandLimit"));
        }
        Ok(())
    }
    pub(super) fn release(&self, host: &mut NativeHost) {
        if host.release() {
            lock(&self.state).log_failed = true;
        }
    }
    /// Busy is refused here so that no resident thread starts for an idle write.
    fn request<T>(
        &self,
        operation: impl FnOnce(mpsc::SyncSender<Result<T>>) -> Operation,
    ) -> Result<T> {
        if self.busy().is_some() {
            return Err(Error::new("Busy"));
        }
        let (reply, receive) = mpsc::sync_channel(1);
        self.dispatch(operation(reply))?;
        receive
            .recv_timeout(lh_host::client::WAIT)
            .map_err(|_| Error::new("RuntimeReadTimeout"))?
    }
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn fixture(&self, records: Vec<lh_core::record::Record>) -> Result<(u64, u64)> {
        self.request(|reply| Operation::Fixture { records, reply })
    }
    pub(crate) fn edit(&self, edit: lh_host::client::Edit) -> Result<(u64, u64)> {
        self.request(|reply| Operation::Edit { edit, reply })
    }
    fn edit_on(&self, host: &mut NativeHost, edit: lh_host::client::Edit) -> Result<(u64, u64)> {
        if lock(&self.state).busy.is_some() {
            return Err(Error::new("Busy"));
        }
        if edit.messages > 8192 {
            return Err(Error::new("EditorLimit"));
        }
        let result = (|| {
            let mut writer = host.writer(&self.path, &lh_host::cancel::Flag::new(false))?;
            if writer.bytes() != edit.end
                || writer.history.messages.len() as u64 != edit.messages
                || [writer.history.epoch, writer.history.order] != edit.revision
            {
                return Err(Error::new("SessionChanged"));
            }
            let frame = match edit.instructions {
                Some(instructions) => {
                    let mut frame = writer
                        .history
                        .frame
                        .clone()
                        .ok_or(Error::new("InvalidSession"))?;
                    frame.instructions = instructions;
                    Some(frame)
                }
                None => None,
            };
            let messages = match edit.entries {
                Some(entries) => entries
                    .into_iter()
                    .map(|entry| match entry {
                        lh_host::client::EditEntry::Keep(index) => writer
                            .history
                            .sources
                            .get(index)
                            .copied()
                            .map(lh_core::record::Entry::Keep)
                            .ok_or(Error::new("InvalidRecord")),
                        lh_host::client::EditEntry::New(message) => {
                            Ok(lh_core::record::Entry::New(message))
                        }
                    })
                    .collect::<Result<Vec<_>>>()?,
                None => writer.history.kept(),
            };
            writer.history.check_sendable(&messages)?;
            let record = lh_core::record::Record::Edit {
                kind: lh_core::record::EditKind::Manual,
                tokens: None,
                frame,
                messages,
            };
            writer.append_with(
                record.clone(),
                lh_host::session::journal::Sync::Fence(lh_host::session::journal::Fence::Saved),
            )?;
            Ok((record, writer.bytes()))
        })();
        self.release(host);
        let (record, end) = result?;
        lock(&self.state).event(crate::execution::Event::Record(record), end)?;
        self.warming.invalidate("conversation edited");
        self.signal.bump();
        Ok((edit.end, end))
    }
    pub(crate) fn reframe(
        &self,
        change: Box<lh_host::client::Reframe>,
    ) -> Result<Option<(u64, u64)>> {
        self.request(|reply| Operation::Reframe { change, reply })
    }
    fn reframe_on(
        &self,
        host: &mut NativeHost,
        change: lh_host::client::Reframe,
    ) -> Result<Option<(u64, u64)>> {
        if lock(&self.state).busy.is_some() {
            return Err(Error::new("Busy"));
        }
        let mut written = Vec::new();
        let result = (|| {
            let mut writer = host.writer(&self.path, &lh_host::cancel::Flag::new(false))?;
            if writer.bytes() != change.end
                || [writer.history.epoch, writer.history.order] != change.revision
            {
                return Err(Error::new("SessionChanged"));
            }
            let start = change.end;
            let (settings, frame) = crate::settings::reframe(writer.history, change)?;
            super::settings::write(&mut writer, settings, Some(frame), &mut written)?;
            Ok(written.last().map(|(_, end)| (start, *end)))
        })();
        self.release(host);
        let range = result?;
        if !written.is_empty() {
            self.warming.invalidate("frame/settings changed");
        }
        let mut state = lock(&self.state);
        for (record, end) in written {
            state.event(crate::execution::Event::Record(record), end)?;
        }
        drop(state);
        self.signal.bump();
        Ok(range)
    }
    pub(crate) fn rewind(&self, seen: u64, count: usize) -> Result<(u64, u64, String)> {
        self.request(|reply| Operation::Rewind { seen, count, reply })
    }
    fn rewind_on(
        &self,
        host: &mut NativeHost,
        seen: u64,
        count: usize,
    ) -> Result<(u64, u64, String)> {
        if lock(&self.state).busy.is_some() {
            return Err(Error::new("Busy"));
        }
        let result = (|| {
            let mut writer = host
                .writer(&self.path, &lh_host::cancel::Flag::new(false))
                .map_err(|error| {
                    if error.name() == Error::FILE_NOT_FOUND {
                        Error::new("NothingToRewind")
                    } else {
                        error
                    }
                })?;
            if writer.bytes() != seen {
                return Err(Error::new("SessionChanged"));
            }
            let nothing = || Error::new("NothingToRewind");
            let rank = writer
                .history
                .rewind_points
                .len()
                .checked_sub(count)
                .filter(|_| count > 0)
                .ok_or_else(nothing)?;
            let point = writer.history.rewind_points.get(rank).ok_or_else(nothing)?;
            let message = writer
                .history
                .message_at(point.source)
                .ok_or_else(nothing)?;
            let prompt = if message.typed() {
                message.content.clone().unwrap_or_default()
            } else {
                String::new()
            };
            let record = lh_core::record::Record::Rewind { to: point.to };
            writer.append_with(
                record.clone(),
                lh_host::session::journal::Sync::Fence(lh_host::session::journal::Fence::Saved),
            )?;
            Ok((record, writer.bytes(), prompt))
        })();
        self.release(host);
        let (record, end, prompt) = result?;
        lock(&self.state).event(crate::execution::Event::Record(record), end)?;
        self.warming.invalidate("conversation edited");
        self.signal.bump();
        Ok((seen, end, prompt))
    }
    pub(super) fn schedule_maintenance(&self) {
        if lock(&self.state).busy.is_some() {
            return;
        }
        // Only real pending work wakes the thread: a warming timer alone is not
        // retention, and a status poll never starts a writer thread.
        if !self.warming.pending_records() && !lock(&self.state).settings_pending {
            return;
        }
        if self.dispatch(Operation::Maintain).is_err()
            && let Some(resident) = lock(&self.resident).as_ref()
        {
            resident.maintenance.store(false, Ordering::Release);
        }
    }
    #[cfg(test)]
    pub(super) fn resident_writer(&self) -> bool {
        self.resident_facts().writer
    }
    #[cfg(test)]
    pub(super) fn resident_facts(&self) -> Facts {
        let (send, receive) = mpsc::sync_channel(1);
        self.dispatch(Operation::Inspect(send)).unwrap();
        receive.recv_timeout(lh_testkit::HANG).unwrap()
    }
}
