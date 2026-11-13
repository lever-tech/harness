//! Temporary opt-in headless entry point for the new session actor.
use super::{Invocation, config_path, exit_code, prompt, session};
use lh_core::{
    conversation::Role,
    error::{Error, Result},
    record::InputOrigin,
};
use lh_daemon::{
    actor::Mail,
    registry::{Post, Registry},
    sessions::{Host, LIVE_BUDGET, Options},
};
use lh_host::{
    cancel::{self, Signals},
    clock::Clock,
    config::Config,
    file,
};
use lh_session::{
    machine::{Delta, Input, Live},
    protocol::Event,
    record::{Done, Outcome, Record},
};
use std::{
    io::Write,
    sync::mpsc::{self, RecvTimeoutError, Sender},
    thread::JoinHandle,
    time::Duration,
};

struct Running {
    inbox: Sender<Post>,
    id: String,
    thread: Option<JoinHandle<()>>,
}

impl Running {
    /// Clients address sessions only through the registry, including cancellation.
    fn mail(&self, mail: Mail) -> Result<()> {
        self.inbox
            .send(Post::Mail {
                id: self.id.clone(),
                mail,
            })
            .map_err(|_| Error::new("RegistryClosed"))
    }
}

impl Drop for Running {
    /// Closes the registry before its host joins every session thread.
    fn drop(&mut self) {
        let _ = self.mail(Mail::Input(Input::Stop));
        let _ = self.inbox.send(Post::Close);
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
    let config = Config::load(&config_path(invocation)?, invocation.get("profile"))?;
    let id = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(Error::new("InvalidSession"))?;
    let options = Options {
        profile: invocation.get("profile").map(str::to_owned),
        model: invocation.get("model").map(str::to_owned),
        effort: invocation
            .get("effort")
            .and_then(lh_core::wire::Effort::parse),
        name: invocation.get("name").map(str::to_owned),
        auto: invocation.has("auto"),
        attended: false,
    };
    let host = Host::new(&config_path(invocation)?, clock.clone()).with_root(id.into(), options);
    let root = path.parent().ok_or(Error::new("InvalidSession"))?;
    let (registry, mailbox) = Registry::new(root.into(), host, LIVE_BUDGET);
    let inbox = registry.inbox();
    let thread = std::thread::Builder::new()
        .name("registry".into())
        .spawn(move || {
            registry.run(mailbox, || clock.moment());
        })?;
    let mut running = Running {
        inbox,
        id: id.into(),
        thread: Some(thread),
    };
    let (reply, created) = mpsc::channel();
    running
        .inbox
        .send(Post::Create {
            tree: None,
            directory: None,
            id: Some(id.into()),
            profile: config.name.clone(),
            reply: reply.into(),
        })
        .map_err(|_| Error::new("RegistryClosed"))?;
    running.id = created
        .recv_timeout(Duration::from_secs(30))
        .map_err(|_| Error::new("RegistryTimeout"))??;
    let mut identity = [0; 8];
    file::fill(&mut identity)?;
    let client = lh_core::digest::hex(&identity);
    let (subscriber, events) = mpsc::sync_channel(256);
    running.mail(Mail::Subscribe(subscriber.into()))?;
    running.mail(Mail::Input(Input::Prompt {
        grant: None,
        client,
        key: 1,
        text,
        origin: InputOrigin::View,
    }))?;
    let mut answer = String::new();
    loop {
        let event = match events.recv_timeout(Duration::from_millis(100)) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => {
                if cancel::check(&cancel::CANCELLED).is_err() {
                    running.mail(Mail::Input(Input::Stop))?;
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
