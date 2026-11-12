//! The native execution scope publishes only after its effects have returned.
use super::*;
impl Session {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn work(
        self: &Arc<Self>,
        mut cfg: Config,
        task: Task,
        name: Option<String>,
        run: Run,
        interactive: bool,
        mut origin: Option<lh_core::trace::Origin>,
        host: &mut NativeHost,
    ) {
        let (mut servers, clock) = {
            let machine = lock(&self.machine);
            (
                Some(machine.servers.as_ref().expect("admitted MCP set").clone()),
                machine.clock.clone(),
            )
        };
        let reported = Arc::new(AtomicU64::new(0));
        let registry = self.registry.upgrade();
        let parent = Some(Parent {
            path: self.path.clone(),
            run: run.id,
        });
        let initial = lock(&self.state).launch.clone();
        let flag = run.handle.clone();
        let run_id = run.id;
        let seen = run.seen;
        let mut mailbox = Mailbox {
            effect_version: 0,
            reported: reported.clone(),
            owner: self.clone(),
            run,
            clock: clock.clone(),
            interactive,
            final_end: None,
        };
        let mut reported_done = None;
        let mut emit = |event| {
            if let Event::Record(done @ Record::Done { .. }) = event {
                reported_done = Some(done);
                return Ok(());
            }
            if matches!(&event, Event::Record(Record::Settings(_))) {
                self.warming.invalidate("settings changed");
            }
            let shows = matches!(&event, Event::Record(_) | Event::Warning { .. });
            let result = lock(&self.state).event(event, reported.load(Ordering::Acquire));
            if shows {
                self.signal.bump();
            }
            result
        };
        let pending = lock(&self.machine).pending.shell.clone().flatten();
        if let Some(shell) = pending {
            cfg.shell = Some(shell);
        }
        self.warming.configure(cfg.file.cache_warming);
        let mut faulted = false;
        let result = catch_unwind(AssertUnwindSafe(|| {
            let mut channels = Channels {
                mailbox: Some(&mut mailbox),
                emit: &mut emit,
                servers: servers.as_deref().expect("active MCP set"),
                sessions: self.sessions.as_deref(),
                end: Some(&reported),
                #[cfg(test)]
                commands: None,
            };
            let start = RunStart {
                input: initial,
                origin: origin.take(),
                registry,
                parent,
                live: Some(self.live.clone()),
                progress: Some(self.progress.clone()),
                run: run_id,
                seen,
            };
            let ended = turn::run(
                &cfg,
                &task,
                &self.path,
                host,
                name.as_deref(),
                &mut channels,
                start,
                flag.flag(),
                &clock,
            );
            faulted = ended.faulted;
            ended.result
        }));
        let panicked = result.is_err();
        if panicked {
            host.journal = None;
            host.release();
        }
        let result = result
            .unwrap_or_else(|_| Err(Error::new("RuntimeEngineFailed")))
            .map_err(|error| self.diagnose_on(host, error));
        if faulted {
            lock(&self.state).log_failed = true;
        }
        self.publish_exit(&mut mailbox, result, panicked, reported_done, &mut servers);
    }
    fn publish_exit(
        &self,
        mailbox: &mut Mailbox,
        result: Result<Outcome>,
        panicked: bool,
        reported_done: Option<Record>,
        servers: &mut Option<Arc<Servers>>,
    ) {
        let refused: Vec<_> = {
            let state = lock(&self.state);
            state
                .admissions
                .routes
                .iter()
                .filter(|(_, route)| route.run == mailbox.run.id)
                .map(|(id, _)| *id)
                .collect()
        };
        let end = mailbox.final_end.take().unwrap_or_else(|| {
            mailbox.run.handle.close();
            Finished {
                run: mailbox.run.id,
                recorded: false,
                done: if panicked {
                    None
                } else {
                    reported_done.or_else(|| Some(Record::done(&result, 0)))
                },
                diagnostic: if panicked {
                    None
                } else {
                    result.as_ref().err().map(crate::diagnostic)
                },
                outcome: result.as_ref().ok().copied(),
                error: result.as_ref().err().map(|e| e.name().into()),
                log_end: mailbox.run.seen,
                sequence: 0,
            }
        });
        let refusal = Failure {
            run: end.run,
            recorded: end.recorded,
            done: end.done.clone(),
            outcome: end.outcome,
            error: end.error.clone(),
            diagnostic: end.diagnostic.clone(),
        };
        drop(servers.take());
        self.publish(&mut mailbox.run, end, None, false, true);
        // Completion is published and the writer returned before the reply to an
        // initial refusal, so the caller inspects idle status at once and the transient
        // Done/facts survive without a RAM receipt.
        for id in refused {
            let route = lock(&self.state).admissions.remove(id);
            if let Some(route) = route {
                let reply = if route.initial {
                    Ok(AdmitReply::Refused(Box::new(refusal.clone())))
                } else {
                    Err(result
                        .as_ref()
                        .err()
                        .cloned()
                        .unwrap_or(Error::new("RuntimeStopping")))
                };
                let _ = route.reply.try_send(reply);
            }
        }
    }
}
