//! Settings transactions run idle or deferred on the sole resident writer.
use super::*;
impl Session {
    /// Accepts a settings change: while idle it writes it now and answers the log range; while busy
    /// it keeps it for when the run releases the log.
    pub(crate) fn settle(
        &self,
        expected: Option<u64>,
        base: Option<&Settings>,
        now: &Settings,
        effort: Option<Effort>,
    ) -> Result<Option<(u64, u64)>> {
        let change = SettingsChange::new(base, now, effort)?;
        // The read happens before the owner's locks, because no disk access goes under them.
        let exists = self.path.join(LOG).exists();
        let mut machine = lock(&self.machine);
        let state = lock(&self.state);
        if state.shutting_down {
            return Err(Error::new("RuntimeStopping"));
        }
        let busy = state.busy;
        let last_run = state.last.as_ref().map_or(0, |end| end.run);
        drop(state);
        if busy != expected && !(busy.is_none() && expected == Some(last_run)) {
            return Err(Error::new("RuntimeChanged"));
        }
        machine.pending.merge(change);
        machine.revision += 1;
        // A name set before the first turn needs no empty session and no lingering
        // runtime. Once a log or work exists, a failed deferred write must stay recoverable.
        lock(&self.state).settings_pending = !machine.pending.empty() && (busy.is_some() || exists);
        if busy.is_some() {
            return Ok(None);
        }
        drop(machine);
        self.apply_settings().map(|(_, written)| written)
    }
    /// Writes the pending settings through the owner's writer unless the worker holds
    /// it: the change stays pending until a write takes it. Reports whether it applied,
    /// and the log range it wrote.
    pub(super) fn apply_settings(&self) -> Result<(bool, Option<(u64, u64)>)> {
        let machine = lock(&self.machine);
        if machine.pending.empty() || lock(&self.state).busy.is_some() {
            return Ok((machine.pending.empty(), None));
        }
        let revision = machine.revision;
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let dispatched = self.dispatch(Operation::Settings(send));
        drop(machine);
        if let Err(error) = dispatched {
            let result = Err(error);
            self.settings_finished(revision, &result);
            return result;
        }
        receive
            .recv()
            .map_err(|_| Error::new("RuntimeEngineFailed"))?
    }
    pub(super) fn apply_settings_on(
        &self,
        host: &mut NativeHost,
    ) -> Result<(bool, Option<(u64, u64)>)> {
        if lock(&self.state).busy.is_some() {
            return Ok((false, None));
        }
        let (pending, revision, fallback) = {
            let machine = lock(&self.machine);
            if machine.pending.empty() {
                return Ok((true, None));
            }
            // The fallback never supplies a new session's shell: settling a name edit must not
            // write a config value into a session whose header holds its own. A view's own
            // change names the profile before any run here.
            let fallback = (machine.cfg.as_ref())
                .map(|cfg| (cfg.name.clone(), cfg.effort))
                .or_else(|| Some((machine.pending.profile.clone()?, None)))
                .map(|(profile, effort)| Settings {
                    name: None,
                    profile,
                    effort,
                    shell: None,
                });
            (machine.pending.clone(), machine.revision, fallback)
        };
        if !self.path.join(LOG).exists() {
            return Ok((false, None));
        }
        let mut written = Vec::new();
        let mut start = 0;
        let result = (|| {
            let mut writer = host.writer(&self.path, &lh_host::cancel::Flag::new(false))?;
            if writer.history.header().is_none() {
                return Ok(false);
            }
            start = writer.bytes();
            let mut settings = (writer.history.settings.clone())
                .or(fallback)
                .ok_or(Error::new("InvalidSettings"))?;
            pending.apply(&mut settings);
            let frame = match pending.frame_effort {
                Some(effort) => {
                    let mut frame =
                        (writer.history.frame.clone()).ok_or(Error::new("InvalidSession"))?;
                    if !frame.wire.efforts().contains(&effort) {
                        return Err(lh_config::settings::invalid_effort(frame.wire.efforts()));
                    }
                    frame.effort = Some(effort);
                    Some(frame)
                }
                None => None,
            };
            write(&mut writer, settings, frame, &mut written)?;
            Ok(true)
        })();
        self.release(host);
        let result = result.and_then(|applied| {
            for (record, _) in &written {
                self.warming.invalidate(match record {
                    Record::Settings(_) => "settings changed",
                    _ => "frame changed",
                });
            }
            let range = written.last().map(|(_, end)| (start, *end));
            let mut state = lock(&self.state);
            for (record, end) in written {
                state.event(Event::Record(record), end)?;
            }
            Ok((applied, range))
        });
        let result = result.map_err(|error| self.diagnose_on(host, error));
        self.settings_finished(revision, &result);
        result
    }
    /// A resident completion or rejected dispatch owns only its captured
    /// revision, so publishing an older result never discards a newer merge.
    pub(super) fn settings_finished(
        &self,
        revision: u64,
        result: &Result<(bool, Option<(u64, u64)>)>,
    ) {
        let mut machine = lock(&self.machine);
        let mut state = lock(&self.state);
        let finished = match result {
            Ok((applied, _)) => *applied,
            Err(_) => true,
        };
        if finished && machine.revision == revision {
            machine.pending = SettingsChange::default();
            state.settings_pending = false;
        }
        drop(state);
        drop(machine);
        if let Err(error) = result {
            if !error.diagnosed() {
                let clock = lock(&self.machine).clock.clone();
                let root = self
                    .sessions
                    .as_deref()
                    .and_then(std::path::Path::parent)
                    .or_else(|| self.path.parent())
                    .unwrap_or(&self.path);
                crate::diagnostics::report(
                    Err(Error::new("DiagnosticNoWriter")),
                    root,
                    Some(&self.live),
                    error.clone(),
                    &clock,
                    &mut |_, _| Ok(()),
                );
            }
            self.signal.bump();
        } else if result.as_ref().is_ok_and(|(_, range)| range.is_some()) {
            self.signal.bump();
        }
    }
}

/// Appends `settings` and `frame` where they change the session, noting each record
/// with its end. It then fences Saved, because even a no-op retry may have reopened a
/// readable suffix from a failed save.
pub(super) fn write(
    writer: &mut lh_host::session::Writer<'_>,
    settings: Settings,
    frame: Option<lh_core::record::Frame>,
    written: &mut Vec<(Record, u64)>,
) -> Result<()> {
    if writer.history.settings.as_ref() != Some(&settings) {
        let record = Record::Settings(settings);
        writer.append(record.clone())?;
        written.push((record, writer.bytes()));
    }
    if let Some(frame) = frame
        && writer.frame(frame.clone())?
    {
        written.push((Record::Frame(frame), writer.bytes()));
    }
    writer
        .journal
        .fence(lh_host::session::journal::Fence::Saved)
}
