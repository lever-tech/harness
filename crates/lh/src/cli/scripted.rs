//! The old runtime headless follower, unchanged during terminal cutover.
use super::*;

/// Scripted output disposition stays local even when an exchange fails.
#[derive(Default)]
pub(super) struct Run {
    pub(super) done: bool,
    pub(super) may_run: bool,
}
impl Run {
    pub(super) fn execute(
        &mut self,
        invocation: &Invocation<'_>,
        out: &mut dyn Write,
        json: bool,
    ) -> Result<Record> {
        // Stdin keeps ordinary signal behavior until this process owns work.
        let prompt = prompt(invocation)?.expect("required by grammar");
        let _signals = Signals::install()?;
        let path = session(invocation)?.expect("required by grammar");
        let paths = Paths::discover()?;
        let (mut cfg, inspection) = prepare(
            &config_path(invocation)?,
            Some(&path),
            &paths,
            invocation,
            true,
        )?;
        let client = match inspection {
            Some(inspection) => inspection.into_client(&cfg)?,
            None => {
                let clock = Clock::from_env();
                lh_host::view::start(&mut cfg, &path, &clock)?;
                lh_host::client::Client::open(&cfg, &path, &paths.sessions, None, clock, START)?
            }
        };
        if invocation.get("session") == Some("new") {
            writeln!(
                std::io::stderr(),
                "lh: session {}",
                session::id::id(&paths.sessions, &client.session)
            )?;
        }
        let progress = std::io::IsTerminal::is_terminal(&std::io::stderr());
        if progress {
            writeln!(std::io::stderr(), "lh: running")?;
        }
        // Text mode: the final reply on stdout once the turn ends, anything the
        // caller must act on as JSON lines on stderr. A reply that calls tools is
        // progress, and a compaction's summary is not the answer.
        let (mut compacting, mut answer) = (false, String::new());
        let mut completed = None;
        let mut emit = |event: Event| -> Result<()> {
            if let Event::Record(record @ Record::Done { .. }) = &event {
                self.done = true;
                completed = Some(record.clone());
            }
            if progress {
                let phase = match &event {
                    Event::Requested => Some("requested"),
                    Event::Generating => Some("generating"),
                    Event::Compacting => Some("compacting"),
                    _ => None,
                };
                if let Some(phase) = phase {
                    writeln!(std::io::stderr(), "lh: {phase}")?;
                }
            }
            if json {
                return output::json(out, &event);
            }
            match &event {
                Event::Compacting => compacting = true,
                Event::Compacted { .. } => compacting = false,
                Event::Record(Record::Message {
                    input: None,
                    message,
                }) if !compacting => {
                    match message.role == Role::Assistant && message.tool_calls.is_empty() {
                        true => answer += message.content.as_deref().unwrap_or_default(),
                        false => answer.clear(),
                    }
                }
                _ => {}
            }
            match &event {
                Event::Warning { .. }
                | Event::Compacted {
                    failure: Failure { error: Some(_), .. },
                    ..
                }
                | Event::Record(Record::Attempt(Attempt { error: Some(_), .. })) => {
                    output::json(&mut std::io::stderr(), &event)
                }
                Event::Record(Record::Policy(PolicyRecord {
                    decision: Some(Action::Ask),
                    approval: None,
                    ..
                })) => output::json(&mut std::io::stderr(), &event),
                _ => Ok(()),
            }
        };
        let seen = client.facts().settled()?.end;
        let admission = match client.admit_report(Admit {
            task: Task::Prompt(prompt),
            seen: Some(seen),
            expected: None,
            scripted: true,
            name: invocation.get("name").map(str::to_owned),
        }) {
            Ok(lh_host::client::AdmitReply::Admitted(admission)) => {
                self.may_run = true;
                admission
            }
            Ok(lh_host::client::AdmitReply::Refused(failure)) => {
                if let Some(record) = failure_done(&failure) {
                    emit(Event::Record(record))?;
                }
                let done = completed.ok_or(Error::new(Error::RUNTIME_PROTOCOL))?;
                remote_failure(&done, failure.diagnostic.as_ref(), invocation.get("config"))?;
                return Ok(done);
            }
            Err(error) => {
                self.may_run = error.class() == Class::Uncertain;
                return Err(error);
            }
        };
        let (failure, own_returned) = follow_scripted(&client, &admission, &mut emit)?;
        if let Some(record) = failure_done(&failure) {
            emit(Event::Record(record))?;
        }
        let diagnostic = failure.diagnostic;
        let completed = completed.ok_or(Error::new(Error::RUNTIME_PROTOCOL))?;
        let Record::Done { outcome, error, .. } = &completed else {
            return Err(Error::new(Error::RUNTIME_PROTOCOL));
        };
        let failure_result = if error.is_some() {
            remote_failure(&completed, diagnostic.as_ref(), invocation.get("config"))
        } else {
            Ok(())
        };
        if !json && error.is_none() {
            // Escaped only for a terminal: a pipe or file gets the reply's
            // bytes, which no escape sequence can reach a screen through.
            match std::io::IsTerminal::is_terminal(&std::io::stdout()) {
                true => output::text(out, &answer)?,
                false => out.write_all(answer.as_bytes())?,
            }
            writeln!(out)?;
            out.flush()?;
            if *outcome == Some(Outcome::ApprovalRequired) {
                writeln!(std::io::stderr(), "lh: approval_required")?;
            }
        }
        if let Some(returned) = own_returned {
            let disposition = if returned.fenced {
                "may have been processed; spend may have occurred; check before resending"
            } else {
                "not processed"
            };
            let envelope = serde_json::json!({"type":"recovered", "disposition":disposition,
            "input":returned});
            if json {
                serde_json::to_writer(&mut *out, &envelope)?;
                writeln!(out)?;
                out.flush()?;
            } else {
                let mut err = std::io::stderr().lock();
                serde_json::to_writer(&mut err, &envelope)?;
                writeln!(err)?;
                err.flush()?;
            }
            client.acknowledge(returned.sequence)?;
        }
        failure_result?;
        Ok(completed)
    }
}
/// Durable records and the run's live lines arrive in log order, as the
/// runtime follows them for every view. A closed output detaches; INT/TERM
/// requests this exact run's cancel.
fn follow_scripted(
    client: &lh_host::client::Client,
    admission: &lh_host::client::Admission,
    emit: &mut dyn FnMut(Event) -> Result<()>,
) -> Result<(lh_runtime::Failure, Option<lh_runtime::Returned>)> {
    let log_end = admission.log_end.unwrap_or(0);
    let run = admission.run;
    let mut cursor = lh_core::projection::Follow {
        log: log_end,
        run,
        live: 0,
        only: true,
    };
    // `Session::start` stores its initial frame without emitting it: the public
    // stream skips it and shows later frame changes.
    let mut bootstrap = log_end == 0;
    let clock = Clock::default();
    let mut stopping = None;
    let mut stops = 0;
    let mut own_returned = None;
    let wake = FollowWake::new()?;
    let mut since = 0;
    let result = (|| loop {
        if cancel::check(&cancel::CANCELLED).is_err() {
            if !cancel::requested() {
                return Err(Error::new("Detached"));
            }
            // Each INT/TERM is one cancel; the second stops the children the first left
            // running, and the grace runs from the first.
            while stops < cancel::requests().min(2) {
                let _ = client.stop(run);
                stops += 1;
            }
            if stopping.is_none() {
                stopping = Some(clock.now() + Duration::from_secs(5));
            }
            if stopping.is_some_and(|end| clock.now() >= end) {
                return Err(Error::new(Error::CANCELLED));
            }
        }
        // What no file holds, whole: the run, the end it reported, the warnings, and
        // the input returned to this one-shot caller once the session changes.
        let status;
        let wait = stopping.map_or(lh_host::client::WATCH, |end| {
            end.saturating_duration_since(clock.now())
        });
        (since, status) = client.watch_serial(since, false, &wake.0, wait)?;
        for (_, content) in &status.warnings {
            emit(Event::Warning {
                content: content.clone(),
            })?;
        }
        for returned in &status.returned {
            if Some(&returned.receipt) == admission.receipt.as_ref() {
                own_returned = Some(returned.clone());
            }
        }
        let through = status.seen.unwrap_or(0);
        drain_scripted(&mut cursor, through, client, &mut bootstrap, emit)?;
        // This connection's own run end, which no later run of another view hides:
        // everything the run wrote was applied before it was published, so the drain
        // above read it all.
        let finished = status
            .ended
            .clone()
            .filter(|failure| failure.run == run && status.busy != Some(run));
        if let Some(finished) = finished {
            return Ok((finished, own_returned));
        }
        if status.busy != Some(run) {
            // The authority no longer runs this turn and names no end: this process never
            // saw it finish.
            return Err(Error::new("RuntimeResultLost"));
        }
    })();
    if result.is_err() && cancel::requested() {
        // Output backpressure can notice the signal before the loop does.
        // Do not retry input; cancel only the accepted run, then boundedly
        // wait without writing to a slow or closed output.
        let _ = client.stop(run);
        let end = clock.now() + Duration::from_secs(5);
        while clock.now() < end {
            match client.watch_serial(
                since,
                false,
                &wake.0,
                end.saturating_duration_since(clock.now()),
            ) {
                Ok((_, status)) if status.ended.as_ref().is_some_and(|end| end.run == run) => break,
                Ok((version, _)) => since = version,
                Err(_) => break,
            }
        }
    }
    result
}
/// Drain what the runtime has applied of this run; no scripted fold.
fn drain_scripted(
    cursor: &mut lh_core::projection::Follow,
    through: u64,
    client: &lh_host::client::Client,
    bootstrap: &mut bool,
    emit: &mut dyn FnMut(Event) -> Result<()>,
) -> Result<()> {
    loop {
        let followed = match client.follow(*cursor, through) {
            lh_core::projection::Answer::Done(followed) => followed,
            // A log another writer moved under this follower: the script
            // stops read here, as it does when the log no longer goes on.
            lh_core::projection::Answer::Stale(_) => return Err(Error::new("SessionChanged")),
            lh_core::projection::Answer::Fatal(error) => return Err(error),
        };
        *cursor = followed.cursor;
        for item in followed.items {
            match item {
                lh_core::projection::Item::Record { record, .. } => {
                    if std::mem::take(bootstrap) && matches!(record, Record::Frame(_)) {
                        continue;
                    }
                    emit(Event::Record(record))?;
                }
                lh_core::projection::Item::Live { live, .. } => emit(live.event())?,
            }
        }
        if !followed.more {
            break;
        }
    }
    Ok(())
}
/// The Done a turn could not write: a preflight refusal or an unwind leaves
/// the log without one, and the caller still needs the outcome and the error.
fn failure_done(failure: &lh_runtime::Failure) -> Option<Record> {
    if failure.recorded {
        return None;
    }
    failure.done.clone()
}
/// Signals wake the serial follower directly; no watcher thread or socket.
struct FollowWake(std::sync::Arc<Wake>);
impl FollowWake {
    fn new() -> Result<Self> {
        let wake = Wake::new()?;
        cancel::wake_on_signal(wake.fd());
        Ok(Self(wake))
    }
}
impl Drop for FollowWake {
    fn drop(&mut self) {
        cancel::wake_on_signal(-1);
    }
}
