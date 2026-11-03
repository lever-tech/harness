//! Admission serializes an idle start and a busy queue over the resident writer.
use super::*;
impl Session {
    pub(crate) fn admit_key_report(
        self: &Arc<Self>,
        view: &str,
        key: lh_core::input::Key,
        admit: Admit,
        launch: &Launch,
    ) -> Result<AdmitReply> {
        lh_host::client::valid_task(&admit.task)?;
        if admit
            .name
            .as_deref()
            .is_some_and(|name| !admit.scripted || !lh_core::text::valid_label(name))
        {
            return Err(Error::new("InvalidSettings"));
        }
        if !lh_core::input::valid_client(&key.client) || key.id == 0 {
            return Err(Error::new("InvalidInputIdentity"));
        }
        let fence = self.fence()?;
        let mut machine = lock(&self.machine);
        let mut state = lock(&self.state);
        if state.shutting_down {
            return Err(Error::new("RuntimeStopping"));
        }
        // A control has no durable prompt identity to reconcile, and neither has a prompt
        // to a session without a log, so a stale idle target is refused before the view,
        // the owner or the disk changes.
        if state.busy.is_none()
            && admit.expected.is_some()
            && (!matches!(&admit.task, Task::Prompt(_)) || fence.is_none())
        {
            return Err(Error::new("RuntimeChanged"));
        }
        if admit.scripted {
            let view = state.views.get_mut(view).ok_or(Error::new("RuntimeView"))?;
            if view.offer.is_some() {
                return Err(Error::new("RecoveryCapability"));
            }
            view.receiver = Receiver::Own;
        }
        if state.busy.is_some() {
            return self.queue_busy(machine, state, view, key, admit);
        }
        let Admit {
            task,
            seen,
            expected,
            scripted,
            name,
        } = admit;
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let attachment_name = state.views.get(view).and_then(|view| view.name.clone());
        state.link = None;
        drop(state);
        let cfg = launch.load()?;
        // Idle operations share this owner's lifetime writer. Only the first
        // creation may use the attachment-time name.
        let run = next_run()?;
        let initial = matches!(&task, Task::Prompt(_)).then_some(key.clone());
        let name = if scripted {
            name
        } else if fence.is_none_or(|end| end == 0) {
            machine.pending.name.clone().unwrap_or(attachment_name)
        } else {
            None
        };
        if let Task::Prompt(text) = &task {
            lock(&self.state).admissions.push(
                text.clone(),
                machine.clock.wall_ms(),
                AdmissionRoute {
                    view: view.into(),
                    key: key.clone(),
                    bytes: text.len(),
                    expected,
                    initial: true,
                    scripted,
                    run,
                    reply: send,
                },
            )?;
        }
        let prompt = matches!(task, Task::Prompt(_));
        let begun = self.begin(
            &mut machine,
            cfg,
            task,
            seen,
            initial,
            run,
            name,
            !scripted,
            None,
            fence,
        );
        let log_end = match begun {
            Ok(end) => end,
            Err(error) => {
                let mut state = lock(&self.state);
                let refused = state
                    .admissions
                    .routes
                    .iter()
                    .find(|(_, route)| route.key == key)
                    .map(|(id, _)| *id);
                if let Some(id) = refused {
                    state.admissions.remove(id);
                }
                return Err(error);
            }
        };
        if let Some(view) = lock(&self.state).views.get_mut(view) {
            view.run = Some(run);
            view.ended = None;
        }
        drop(machine);
        if prompt {
            receive
                .recv()
                .map_err(|_| Error::new("RuntimeEngineFailed"))?
        } else {
            Ok(AdmitReply::Admitted(Admission {
                receipt: None,
                run,
                queued: false,
                log_end,
            }))
        }
    }
    /// Queues into exactly the observed busy run, then releases every admission lock before it
    /// awaits the resident engine's durable receipt.
    fn queue_busy(
        &self,
        machine: MutexGuard<'_, Machine>,
        mut state: MutexGuard<'_, State>,
        view: &str,
        key: lh_core::input::Key,
        admit: Admit,
    ) -> Result<AdmitReply> {
        let run = state.busy.expect("busy admission");
        let Task::Prompt(text) = admit.task else {
            return Err(Error::new("SessionBusy"));
        };
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let route = AdmissionRoute {
            view: view.into(),
            key,
            bytes: text.len(),
            expected: admit.expected,
            initial: false,
            scripted: admit.scripted,
            run,
            reply: send,
        };
        state
            .admissions
            .push(text, machine.clock.wall_ms(), route)?;
        drop(state);
        drop(machine);
        self.signal.bump();
        receive
            .recv()
            .map_err(|_| Error::new("RuntimeEngineFailed"))?
    }
    /// Reads a complete boundary before the admission locks are taken; the resident writer verifies
    /// it independently under its journal lock.
    pub(super) fn fence(&self) -> Result<Option<u64>> {
        session::complete_end(&self.path)
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn begin(
        self: &Arc<Self>,
        machine: &mut Machine,
        cfg: Config,
        task: Task,
        seen: Option<u64>,
        initial: Option<lh_core::input::Key>,
        run: u64,
        name: Option<String>,
        interactive: bool,
        origin: Option<lh_core::trace::Origin>,
        fence: Option<u64>,
    ) -> Result<Option<u64>> {
        if machine
            .variables
            .as_ref()
            .is_some_and(|variables| !variables.serves(&cfg.variables))
        {
            // Capacity is reserved before anything is taken or swapped; the worker alone takes the
            // old map and batch-stops its processes.
            if let Some(servers) = &machine.servers {
                self.reaper.try_retire(servers)?;
                machine.servers = None;
            }
        }
        let log_end = fence;
        // Even an unobserved idle start gets a guard against intervening
        // writes and an exact completion boundary.
        let seen = Some(seen.unwrap_or(log_end.unwrap_or(0)));
        let clock = machine.clock.clone();
        machine
            .servers
            .get_or_insert_with(|| Arc::new(Servers::new(clock)));
        machine.variables = Some(cfg.variables.clone());
        let target = self.target(run, seen);
        {
            let mut state = lock(&self.state);
            if state.shutting_down {
                return Err(Error::new("RuntimeStopping"));
            }
            // The admission guard may name a physical complete boundary, but only the resident
            // fold, once validated and applied, publishes it to views.
            state.busy = Some(run);
            state.log_failed = false;
            state.restarted = None;
            state.launch = initial;
            state.handle = Some(target.handle.clone());
        }
        self.warming.invalidate("waiting for real request");
        self.warming.set_active(true);
        let interactive = interactive && self.approvals;
        if let Err(error) = self.dispatch(Operation::Run {
            cfg: Box::new(cfg.clone()),
            task,
            name,
            run: target,
            interactive,
            origin,
        }) {
            let mut state = lock(&self.state);
            state.busy = None;
            state.launch = None;
            state.handle = None;
            drop(state);
            self.warming.set_active(false);
            return Err(error);
        }
        machine.cfg = Some(cfg);
        self.signal.bump();
        Ok(log_end)
    }
}
