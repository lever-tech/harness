//! Temporary opt-in headless entry point for the new session actor.
use super::{Invocation, apply, config_path, exit_code, prompt, session};
use lh_core::{
    conversation::Role,
    error::{Error, Result},
    record::InputOrigin,
};
use lh_daemon::{
    actor::{Actor, Handle, Mail},
    log::Log,
    open,
    workers::Host,
};
use lh_host::{
    cancel::{self, Signals},
    clock::Clock,
    config::Config,
    file::{self, Directory},
};
use lh_session::{
    fold::State,
    machine::{Delta, Input, Live, Now},
    protocol::Event,
    record::{Done, Outcome, Record},
};
use std::{
    io::Write,
    sync::mpsc::{self, RecvTimeoutError},
    thread::JoinHandle,
    time::Duration,
};

struct Running {
    handle: Handle,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Running {
    /// Stops work before closing the actor, also on a broken output pipe.
    fn drop(&mut self) {
        self.handle.send(Input::Stop);
        let _ = self.handle.mail(Mail::Close);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Creates or resumes a file-backed actor and prints one completed turn.
pub(super) fn run(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let text = prompt(invocation)?.expect("required by grammar");
    let _signals = Signals::install()?;
    let path = session(invocation)?.expect("required by grammar");
    let clock = Clock::from_env();
    file::create_dir(&path)?;
    let dir = Directory::open(&path)?;
    let saved = if path.join(lh_daemon::log::NAME).try_exists()? {
        let (_log, records) = Log::open(&dir)?;
        Some(State::replay(&records)?)
    } else {
        None
    };
    let last = saved
        .as_ref()
        .and_then(State::settings)
        .map(|settings| settings.profile.as_str());
    let profile = invocation.get("profile").or(last);
    let mut config = Config::load(&config_path(invocation)?, profile)?;
    if let Some(settings) = saved.as_ref().and_then(State::settings) {
        if settings.profile != config.name {
            return Err(Error::new("SettingsChanged"));
        }
        config.effort = settings.effort;
        if invocation
            .get("name")
            .is_some_and(|name| settings.name.as_deref() != Some(name))
        {
            return Err(Error::new("SettingsChanged"));
        }
    }
    let mut config = apply(config, invocation)?;
    config.shell = match &saved {
        Some(state) => state.shell().cloned(),
        None => Some(lh_host::view::shell(&config, &clock)?),
    };
    let (mut opening, machine) = open::configured(&config, &clock)?;
    if let Some(name) = invocation.get("name")
        && let Record::Settings(settings) = &mut opening[2]
    {
        settings.name = Some(name.into());
    }
    if let Some(state) = &saved
        && let Record::Frame(frame) = &opening[1]
        && state.frame() != Some(frame)
    {
        return Err(Error::new("FrameChanged"));
    }
    let workers = Host::new(config, &path, clock.clone());
    let now = || Now {
        at: clock.moment(),
        wall: clock.wall(),
    };
    let (actor, mailbox) = match saved {
        Some(_) => Actor::open(&dir, machine, workers, now())?,
        None => Actor::create(&dir, &opening, machine, workers)?,
    };
    let mut identity = [0; 8];
    file::fill(&mut identity)?;
    let client = lh_core::digest::hex(&identity);
    let handle = actor.handle();
    let (subscriber, events) = mpsc::sync_channel(256);
    let _ = handle.mail(Mail::Subscribe(subscriber.into()));
    let worker_clock = clock.clone();
    let thread = std::thread::Builder::new()
        .name("session".into())
        .spawn(move || {
            actor.run(mailbox, || Now {
                at: worker_clock.moment(),
                wall: worker_clock.wall(),
            });
        })?;
    let running = Running {
        handle,
        thread: Some(thread),
    };
    running.handle.send(Input::Prompt {
        client,
        key: 1,
        text,
        origin: InputOrigin::View,
    });
    let mut answer = String::new();
    loop {
        let event = match events.recv_timeout(Duration::from_millis(100)) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => {
                if cancel::check(&cancel::CANCELLED).is_err() {
                    running.handle.send(Input::Stop);
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return Err(Error::new("SessionClosed")),
        };
        if invocation.has("json") {
            json_event(out, &event)?;
        }
        match event {
            Event::Record { record, .. } => match record.as_ref() {
                Record::Message { message, .. } => {
                    if message.role == Role::Assistant && message.tool_calls.is_empty() {
                        answer.push_str(message.content.as_deref().unwrap_or_default());
                    } else {
                        answer.clear();
                    }
                }
                Record::Done(done) => {
                    if !invocation.has("json") && !answer.is_empty() {
                        writeln!(out, "{answer}")?;
                    }
                    out.flush()?;
                    return finish(done);
                }
                _ => {}
            },
            Event::Refused { error, .. } | Event::Fault(error) => {
                writeln!(std::io::stderr(), "lh: {error}")?;
                return Ok(1);
            }
            _ => {}
        }
    }
}

/// Maps the machine's terminal outcome to the existing headless exit contract.
fn finish(done: &Done) -> Result<u8> {
    if let Some(failure) = &done.failure {
        let cause = failure
            .detail
            .as_deref()
            .or(failure.error.as_deref())
            .unwrap_or("Failed");
        writeln!(std::io::stderr(), "lh: {cause}")?;
        return Ok(exit_code(failure.error.as_deref().unwrap_or("Failed")));
    }
    Ok(match done.outcome {
        Outcome::Completed => 0,
        Outcome::ApprovalRequired => 4,
        Outcome::Cancelled => 130,
        Outcome::Failed => 1,
    })
}

/// Prints durable records and live facts without giving the in-process protocol a wire schema.
fn json_event(out: &mut dyn Write, event: &Event) -> Result<()> {
    let value = match event {
        Event::Record { record, .. } => serde_json::to_value(record.as_ref())?,
        Event::Status(status) => serde_json::json!({"type":"status", "status":status}),
        Event::Live(Live::Delta(Delta::Text(content))) => {
            serde_json::json!({"type":"text", "content":content})
        }
        Event::Live(Live::Delta(Delta::Reasoning(content))) => {
            serde_json::json!({"type":"reasoning", "content":content})
        }
        Event::Live(Live::Delta(Delta::Call)) => serde_json::json!({"type":"generating"}),
        Event::Live(Live::Dropped) => serde_json::json!({"type":"dropped"}),
        Event::Fault(error) | Event::Refused { error, .. } => {
            serde_json::json!({"type":"error", "error":error})
        }
        _ => return Ok(()),
    };
    serde_json::to_writer(&mut *out, &value)?;
    writeln!(out)?;
    Ok(())
}
