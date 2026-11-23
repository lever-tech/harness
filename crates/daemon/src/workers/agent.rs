//! Child calls wait in the registry, never in a worker thread.
use super::{Job, Registry, Settings, output};
use crate::{
    actor::Handle,
    registry::{Post, agents::Ask},
};
use lh_core::{
    conversation::{AgentAction, Message},
    error::Error,
    grant::Grant,
    value::Load,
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

/// Uses a short preparation thread for bounded input reads; the callback owns the wait.
pub(super) fn start(
    settings: Arc<Settings>,
    registry: &Registry,
    mut call: AgentCall,
    number: usize,
    loads: Vec<Load>,
    grant: Arc<Grant>,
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
            let ask = loaded(&settings, &mut call, &loads).and_then(|()| ask(&call, grant));
            let reply: crate::registry::agents::Reply = Box::new(move |given| {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    output::agent(
                        &settings,
                        call.tool_call_id,
                        number,
                        call.arguments.store.as_deref(),
                        started,
                        given,
                    )
                }))
                .unwrap_or_else(|_| Err(Error::new("WorkerPanicked")))
                .map_err(|error| error.name().into());
                let delivered = result.is_ok();
                terminal.send(result);
                delivered
            });
            match ask {
                Err(error) => {
                    let _ = reply(Err(error));
                }
                Ok(ask) => {
                    if cancel::check(&flag).is_err() {
                        let _ = reply(Err("Cancelled".into()));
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

/// What the registry is asked: all of it is the machine's call, as the log has it.
fn ask(call: &AgentCall, grant: Arc<Grant>) -> std::result::Result<Ask, String> {
    match &call.arguments.action {
        AgentAction::Send {
            name,
            profile,
            prompt,
            ..
        } => {
            let profile = profile.as_deref().unwrap_or_default();
            Ok(Ask::Send {
                name: name.clone(),
                profile: profile.into(),
                prompt: prompt.clone(),
                directory: call.directory.clone(),
                dispatch: call.dispatch.clone().ok_or("MissingDispatch")?,
                grant,
            })
        }
        AgentAction::Wait { names, timeout } => Ok(Ask::Wait {
            names: names.clone(),
            timeout_s: *timeout,
        }),
        AgentAction::Stop { name } => Ok(Ask::Stop { name: name.clone() }),
    }
}

/// Ends a child's prompt with the output its parent loads for it.
fn loaded(
    settings: &Settings,
    call: &mut AgentCall,
    loads: &[Load],
) -> std::result::Result<(), String> {
    let AgentAction::Send {
        prompt,
        load: Some(load),
        ..
    } = &mut call.arguments.action
    else {
        return Ok(());
    };

    let input = output::input(settings, loads, "prompt")
        .map_err(|error| error.report(false))?
        .ok_or("MissingLoad")?;

    super::load::append(prompt, input, load)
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
