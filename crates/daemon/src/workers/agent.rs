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
use lh_session::machine::{AgentCall, Input};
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

/// Uses a short preparation thread for paging; the returned callback owns the wait.
pub(super) fn start(
    settings: Arc<Settings>,
    registry: &Registry,
    call: AgentCall,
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
            let number = match output::addresses(&terminal.back, &terminal.call, None, &flag) {
                Ok((number, _)) => number,
                Err(error) => {
                    terminal.send(Err(error.name().into()));
                    return;
                }
            };
            let ask = ask(&settings, &call);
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
            load,
        } => {
            if load.is_some() {
                return Err("agent send with load is not available until resolved input addresses are supplied".into());
            }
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
