//! Child calls wait in the registry, never in a worker thread.
use super::{Job, Registry, Settings, output};
use crate::{
    actor::Handle,
    registry::{Post, agents::Ask},
};
use lh_core::{
    conversation::{AgentAction, Message},
    error::Error,
};
use lh_host::cancel::{self, Flag};
use lh_session::{
    fold::Addresses,
    machine::{AgentCall, Input},
};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

struct Terminal {
    back: Handle,
    call: String,
    done: Arc<AtomicBool>,
    sent: bool,
}

impl Terminal {
    /// Marks completion before sending, so the actor can immediately start its next call.
    fn send(mut self, ran: std::result::Result<Message, String>) {
        self.sent = true;
        self.done.store(true, Ordering::Release);
        self.back.send(Input::Ran {
            call: self.call.clone(),
            ran: ran.map(Box::new),
        });
    }
}

impl Drop for Terminal {
    /// A discarded registry callback or unwinding preparation still answers exactly once.
    fn drop(&mut self) {
        if !self.sent {
            self.done.store(true, Ordering::Release);
            self.back.send(Input::Ran {
                call: self.call.clone(),
                ran: Err("AgentWorkerLost".into()),
            });
        }
    }
}

/// Uses a short preparation thread for bounded input reads; the callback owns the wait.
pub(super) fn start(
    settings: Arc<Settings>,
    registry: &Registry,
    mut call: AgentCall,
    addresses: Addresses,
    back: Handle,
) -> Option<Job<String>> {
    let cancel = Arc::new(Flag::new(false));
    let flag = cancel.clone();
    let completed = Arc::new(AtomicBool::new(false));
    let done = completed.clone();
    let id = call.tool_call_id.clone();
    let key = id.clone();
    let thread_key = key.clone();
    let reply = back.clone();
    let parent = registry.parent.clone();
    let inbox = registry.inbox.clone();
    let spawned = thread::Builder::new().name("agent".into()).spawn(move || {
        let terminal = Terminal {
            back: reply,
            call: id,
            done,
            sent: false,
        };
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let started = settings.clock.moment();
            let number = addresses.number;
            let ask = loaded(&settings, &mut call, addresses.load.as_deref())
                .and_then(|()| ask(&settings, &call));
            let store = call.arguments.store.clone();
            let reply: crate::registry::agents::Reply = Box::new(move |given| {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    output::text(
                        &settings,
                        number,
                        call.tool_call_id,
                        store.as_deref(),
                        started,
                        given,
                    )
                }))
                .unwrap_or_else(|_| Err(Error::new("WorkerPanicked")))
                .map_err(|error| error.name().into());
                terminal.send(result);
            });
            match ask {
                Err(error) => reply(Err(error)),
                Ok(ask) => {
                    if cancel::check(&flag).is_err() {
                        reply(Err("Cancelled".into()));
                        return;
                    }
                    let _ = inbox.send(Post::Agent {
                        parent: parent.clone(),
                        call: thread_key.clone(),
                        ask,
                        reply,
                    });
                    // A kill that raced preparation must follow the Agent, not precede it.
                    if cancel::check(&flag).is_err() {
                        let _ = inbox.send(Post::Kill {
                            parent,
                            call: thread_key,
                        });
                    }
                }
            }
        }));
    });
    match spawned {
        Ok(thread) => Some(Job {
            key,
            cancel,
            completed,
            thread,
        }),
        Err(error) => {
            back.send(Input::Ran {
                call: key,
                ran: Err(Error::from(error).name().into()),
            });
            None
        }
    }
}

/// Settles only the parent's configuration and durable dispatch, never registry state.
fn ask(settings: &Settings, call: &AgentCall) -> std::result::Result<Ask, String> {
    match &call.arguments.action {
        AgentAction::Send {
            name,
            profile,
            prompt,
            ..
        } => {
            let profile = profile.as_deref().unwrap_or_default();
            let allowed = &settings.config.profile.agents;
            if !allowed.iter().any(|name| name == profile) {
                let profiles = match allowed.as_slice() {
                    [] => "no profile is available now".into(),
                    names => format!("the profiles are {}", names.join(", ")),
                };
                return Err(format!(
                    "profile {profile:?} cannot be started here; {profiles}"
                ));
            }
            Ok(Ask::Send {
                name: name.clone(),
                profile: profile.into(),
                prompt: prompt.clone(),
                shell: settings.config.shell.clone().ok_or("MissingShell")?,
                dispatch: call.dispatch.clone().ok_or("MissingDispatch")?,
                limit: settings.config.profile.max_running_agents.0 as usize,
            })
        }
        AgentAction::Wait { names, timeout } => Ok(Ask::Wait {
            names: names.clone(),
            timeout_s: *timeout,
        }),
        AgentAction::Stop { name } => Ok(Ask::Stop { name: name.clone() }),
    }
}

/// Adds loaded text with the old two-newline separator, bounding metadata and the actual read.
fn loaded(
    settings: &Settings,
    call: &mut AgentCall,
    artifact: Option<&str>,
) -> std::result::Result<(), String> {
    use lh_core::conversation::PROMPT_LIMIT;
    use lh_host::file::Directory;
    use std::io::Read;

    let AgentAction::Send {
        prompt,
        load: Some(load),
        ..
    } = &mut call.arguments.action
    else {
        return Ok(());
    };
    let dir = Directory::open(&settings.directory).map_err(|error| error.report(false))?;
    let input = output::input(settings, &dir, Some(load), artifact)
        .map_err(|error| error.report(false))?
        .expect("load requested");
    let over = || {
        format!(
            "load {load:?} makes the prompt over {} KiB",
            PROMPT_LIMIT / 1024
        )
    };
    let left = PROMPT_LIMIT
        .checked_sub(prompt.len())
        .and_then(|n| n.checked_sub(2))
        .ok_or_else(over)?;
    if input.metadata().map_err(|error| error.to_string())?.len() > left as u64 {
        return Err(over());
    }
    let mut text = String::new();
    input
        .take(left as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| format!("load {load:?} is not text"))?;
    if text.len() > left {
        return Err(over());
    }
    prompt.push_str("\n\n");
    prompt.push_str(&text);
    if !lh_core::text::valid(prompt, PROMPT_LIMIT) {
        return Err(over());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actor::{self, Mail};

    /// A registry that drops a wait callback still gives its parent exactly one terminal input.
    #[test]
    fn lost_callback_answers_once() {
        let (back, mailbox) = actor::mailbox();
        let done = Arc::new(AtomicBool::new(false));
        drop(Terminal {
            back,
            call: "c".into(),
            done: done.clone(),
            sent: false,
        });
        assert!(done.load(Ordering::Acquire));
        assert!(
            matches!(mailbox.try_recv(), Ok(Mail::Input(Input::Ran { call, ran: Err(error) }))
            if call == "c" && error == "AgentWorkerLost")
        );
        assert!(mailbox.try_recv().is_err());
    }
}
