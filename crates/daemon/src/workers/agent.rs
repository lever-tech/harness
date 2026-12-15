//! Child calls wait in the registry, never in a worker thread.
use super::{Job, Registry, Settings, output};
use crate::{
    actor::Handle,
    registry::{
        Post,
        agents::{Ack, Answer, Ask, Body},
    },
};
use lh_core::{
    conversation::{AgentAction, Message},
    error::Error,
    grant::Grant,
    model::Effort,
    value::Load,
};
use lh_host::cancel::{self, Flag};
use lh_session::machine::{AgentCall, Input};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex,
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
    fn send(mut self, ran: std::result::Result<Message, String>) -> bool {
        self.sent = true;
        self.done.store(true, Ordering::Release);
        self.back.send(Input::Ran {
            call: self.call.clone(),
            ran: ran.map(Box::new),
        })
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
    let finish = Arc::new(Mutex::new(super::Finish::Pending));
    let finish_slot = finish.clone();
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
            let (model, effort) = match &call.arguments.action {
                AgentAction::Send { name, .. } => (
                    call.agent_model
                        .clone()
                        .or_else(|| settings.config.profile.agent_models.get(name).cloned()),
                    call.agent_effort
                        .map(|effort| vec![effort])
                        .or_else(|| settings.config.profile.agent_efforts.get(name).cloned()),
                ),
                _ => (None, None),
            };
            let ask = loaded(&settings, &mut call, &loads)
                .and_then(|attachment| ask(&call, grant, model, effort, attachment));
            let work_flag = flag.clone();
            let reply: crate::registry::agents::Reply = Box::new(move |given, ack| {
                let needs_io = cancel::check(&work_flag).is_ok()
                    && matches!(
                        &given,
                        Ok(Answer::Wait { sections, .. })
                            if sections
                                .iter()
                                .any(|section| matches!(section.body, Some(Body::Answer(_))))
                    );
                let deliver_flag = work_flag.clone();
                let work = move || {
                    if cancel::check(&work_flag).is_err() {
                        let _ = terminal.send(Err(Error::CANCELLED.into()));
                        return;
                    }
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
                    // Deliver to the parent and commit `known.told`/`known.given`
                    // together on the registry thread only if delivery succeeds
                    // and the call was not cancelled meanwhile.
                    match result {
                        Ok((message, undelivered)) => {
                            ack.deliver(undelivered, move || {
                                if cancel::check(&deliver_flag).is_err() {
                                    let _ = terminal.send(Err(Error::CANCELLED.into()));
                                    return false;
                                }
                                terminal.send(Ok(message))
                            });
                        }
                        Err(error) => {
                            let _ = terminal.send(Err(error));
                        }
                    }
                };

                let mut slot = lh_core::lock(&finish_slot);
                if matches!(*slot, super::Finish::Closed) {
                    drop(slot);
                    // Parent worker host already dropped: skip I/O, spawn, and ack.
                    drop(work);
                    return;
                }

                if !needs_io {
                    drop(slot);
                    work();
                    return;
                }

                // Offload object-store writes (`Objects::put` + fsync) off the registry thread.
                match thread::Builder::new()
                    .name("agent-output".into())
                    .spawn(work)
                {
                    Ok(handle) => *slot = super::Finish::Spawned(handle),
                    Err(_) => {
                        // `work` was dropped along with `terminal` (sending `AgentWorkerLost`)
                        // and `ack` (leaving `known.told`/`known.given` uncommitted).
                    }
                }
            });
            match ask {
                Err(error) => {
                    reply(Err(error), Ack::noop());
                }
                Ok(ask) => {
                    if cancel::check(&flag).is_err() {
                        reply(Err("Cancelled".into()), Ack::noop());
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
            finish: Some(finish),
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
fn ask(
    call: &AgentCall,
    grant: Arc<Grant>,
    model: Option<String>,
    effort: Option<Vec<Effort>>,
    attachment: Option<(String, Vec<u8>)>,
) -> std::result::Result<Ask, String> {
    match &call.arguments.action {
        AgentAction::Send {
            name,
            profile,
            prompt,
            ..
        } => {
            // The model names the child by whatever its own profile shows it
            // by; what runs is the profile that name shadows, if any.
            let profile = grant.own().target(profile.as_deref().unwrap_or_default());
            let profile = profile.to_owned();
            Ok(Ask::Send {
                name: name.clone(),
                profile,
                model,
                effort,
                prompt: prompt.clone(),
                directory: call.directory.clone(),
                dispatch: call.dispatch.clone().ok_or("MissingDispatch")?,
                grant,
                attachment,
            })
        }
        AgentAction::Wait { names, timeout } => Ok(Ask::Wait {
            names: names.clone(),
            timeout_s: *timeout,
        }),
        AgentAction::Stop { name } => Ok(Ask::Stop { name: name.clone() }),
        // A status is a wait that does not wait: what runs is idle or not,
        // and the answer says so now.
        AgentAction::Status { names } => Ok(Ask::Wait {
            names: names.clone(),
            timeout_s: Some(0),
        }),
    }
}

/// Ends a child's prompt with the output its parent loads for it: text is
/// appended to `prompt`, while supported media is returned to be uploaded into
/// the child's own `objects/` store and attached to its message.
fn loaded(
    settings: &Settings,
    call: &mut AgentCall,
    loads: &[Load],
) -> std::result::Result<Option<(String, Vec<u8>)>, String> {
    use std::io::{Read, Seek};

    let AgentAction::Send {
        prompt,
        attach: Some(attach),
        ..
    } = &mut call.arguments.action
    else {
        return Ok(None);
    };

    let mut input = output::input(settings, loads, "prompt")
        .map_err(|error| error.report(false))?
        .ok_or("MissingLoad")?;

    let mut head = Vec::new();
    (&mut input)
        .take(12)
        .read_to_end(&mut head)
        .map_err(|error| error.to_string())?;

    if let Some(kind) = lh_host::media::magic(&head) {
        let bytes =
            super::load::whole_bytes(input, head, attach).map_err(|error| error.report(false))?;
        let name = lh_core::media::sanitize_name(attach, "file", Some(kind.extension()));
        return Ok(Some((name, bytes)));
    }

    input.rewind().map_err(|error| error.to_string())?;
    super::load::append(prompt, input, attach)?;
    Ok(None)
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

    fn test_settings(path: &std::path::Path) -> Arc<Settings> {
        let config_path = path.join("config.yaml");
        let profile = lh_testkit::profile("fixture", "https://fixture.invalid/model");
        lh_testkit::write(&config_path, lh_testkit::single(profile));
        let config = lh_host::config::Config::load(&config_path, None, None).unwrap();
        let clock = lh_host::clock::Clock::test(None);
        Arc::new(Settings {
            servers: Arc::new(lh_host::mcp::Servers::configured(clock.clone(), &config)),
            config,
            clock,
            directory: path.into(),
            key: String::new(),
            affinity: Mutex::new(None),
            limits: crate::workers::limits::Runs::default(),
        })
    }

    fn wait_call(id: &str) -> AgentCall {
        AgentCall {
            tool_call_id: id.into(),
            arguments: lh_core::conversation::AgentArguments {
                action: AgentAction::Wait {
                    names: vec!["a".into()],
                    timeout: None,
                },
                store: None,
            },
            dispatch: None,
            directory: std::path::PathBuf::new(),
            agent_model: None,
            agent_effort: None,
        }
    }

    /// A parent whose own layer shadows `reviewer` under `builder`, as the
    /// config of a profile that lists `{profile: reviewer, name: builder}` says.
    fn shadowing() -> Arc<Grant> {
        Arc::new(Grant::root(
            lh_core::grant::Tree::default(),
            lh_core::grant::Layer {
                profile: "lead".into(),
                agents: ["builder".into()].into_iter().collect(),
                agent_targets: [("builder".into(), "reviewer".into())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        ))
    }

    fn send_call(id: &str, profile: Option<&str>) -> AgentCall {
        AgentCall {
            tool_call_id: id.into(),
            arguments: lh_core::conversation::AgentArguments {
                action: AgentAction::Send {
                    name: "audit".into(),
                    profile: profile.map(str::to_owned),
                    prompt: "look at it".into(),
                    attach: None,
                },
                store: None,
            },
            dispatch: Some(lh_core::record::Dispatch {
                turn: 1,
                tool_call_id: id.into(),
                parent_bytes: 12,
            }),
            directory: std::path::PathBuf::new(),
            agent_model: None,
            agent_effort: None,
        }
    }

    #[test]
    fn a_child_runs_the_profile_the_parents_name_shadows() {
        let Ask::Send { profile, name, .. } = ask(
            &send_call("c1", Some("builder")),
            shadowing(),
            None,
            None,
            None,
        )
        .unwrap() else {
            panic!("a send stays a send");
        };

        assert_eq!((name, profile), ("audit".to_owned(), "reviewer".to_owned()));

        // A plain name runs the profile of its own name.
        let plain = Grant::root(
            lh_core::grant::Tree::default(),
            lh_core::grant::Layer {
                profile: "lead".into(),
                agents: ["reviewer".into()].into_iter().collect(),
                ..Default::default()
            },
        );
        let Ask::Send { profile, .. } = ask(
            &send_call("c2", Some("reviewer")),
            Arc::new(plain),
            None,
            None,
            None,
        )
        .unwrap() else {
            panic!("a send stays a send");
        };
        assert_eq!(profile, "reviewer");
    }

    fn wait_answer() -> Answer {
        Answer::Wait {
            sections: vec![crate::registry::agents::Section {
                name: "a".into(),
                header: "a (reviewer): done · 1 turn".into(),
                body: Some(Body::Answer(Arc::from("full child output"))),
            }],
        }
    }

    /// Dropping/joining a job before `reply` runs sets `Finish::Closed` so the
    /// late callback skips object-store I/O, thread spawn, and `Ack` delivery.
    #[test]
    fn closed_finish_slot_skips_io_spawn_and_ack() {
        let dir = lh_testkit::tempdir();
        let (inbox, posts) = std::sync::mpsc::channel();
        let (back, mailbox) = actor::mailbox();
        let registry = Registry {
            parent: "root".into(),
            inbox,
        };
        let job = start(
            test_settings(dir.path()),
            &registry,
            wait_call("c1"),
            1,
            Vec::new(),
            Arc::new(Grant::default()),
            back,
        )
        .unwrap();

        let reply = match posts.recv().unwrap() {
            Post::Agent { reply, .. } => reply,
            _ => panic!("expected Post::Agent"),
        };

        // Joining the job marks Finish::Closed before the late callback fires.
        job.join();

        let acked = Arc::new(AtomicBool::new(false));
        let acked_flag = acked.clone();
        let ack = Ack::new(move |_, deliver| {
            acked_flag.store(true, Ordering::Release);
            let _ = deliver();
        });
        reply(Ok(wait_answer()), ack);

        assert!(!acked.load(Ordering::Acquire));
        assert!(!dir.path().join("objects").exists());
        assert!(matches!(
            mailbox.try_recv(),
            Ok(Mail::Input(Input::Ran { call, ran: Err(error) }))
                if call == "c1" && error == "AgentWorkerLost"
        ));
    }

    /// `Job::join` waits for an in-flight `Finish::Spawned` `"agent-output"`
    /// thread to complete cleanly before returning.
    #[test]
    fn join_waits_for_spawned_agent_output_thread() {
        let dir = lh_testkit::tempdir();
        let (inbox, posts) = std::sync::mpsc::channel();
        let (back, mailbox) = actor::mailbox();
        let registry = Registry {
            parent: "root".into(),
            inbox,
        };
        let job = start(
            test_settings(dir.path()),
            &registry,
            wait_call("c2"),
            1,
            Vec::new(),
            Arc::new(Grant::default()),
            back,
        )
        .unwrap();

        let reply = match posts.recv().unwrap() {
            Post::Agent { reply, .. } => reply,
            _ => panic!("expected Post::Agent"),
        };

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let ack = Ack::new(move |_, deliver| {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            assert!(deliver());
        });
        reply(Ok(wait_answer()), ack);
        entered_rx.recv().unwrap();

        let (joined_tx, joined_rx) = std::sync::mpsc::channel();
        let joiner = thread::spawn(move || {
            job.join();
            let _ = joined_tx.send(());
        });

        // Release the ack so the spawned thread finishes and `job.join()` unblocks.
        release_tx.send(()).unwrap();
        joined_rx.recv().unwrap();
        joiner.join().unwrap();

        assert!(matches!(
            mailbox.try_recv(),
            Ok(Mail::Input(Input::Ran { call, ran: Ok(_) })) if call == "c2"
        ));
    }

    /// Cancellation arriving after `output::agent` finishes but before
    /// `Post::Delivered` runs returns `false` (leaving marks uncommitted) and
    /// answers the parent with `Cancelled`.
    #[test]
    fn cancel_before_ack_delivery_returns_false_and_sends_cancelled() {
        let dir = lh_testkit::tempdir();
        let (inbox, posts) = std::sync::mpsc::channel();
        let (back, mailbox) = actor::mailbox();
        let registry = Registry {
            parent: "root".into(),
            inbox,
        };
        let job = start(
            test_settings(dir.path()),
            &registry,
            wait_call("c3"),
            1,
            Vec::new(),
            Arc::new(Grant::default()),
            back,
        )
        .unwrap();

        let reply = match posts.recv().unwrap() {
            Post::Agent { reply, .. } => reply,
            _ => panic!("expected Post::Agent"),
        };

        let (deliver_tx, deliver_rx) = std::sync::mpsc::channel();
        let ack = Ack::new(move |_, deliver| {
            let _ = deliver_tx.send(deliver);
        });
        reply(Ok(wait_answer()), ack);

        // `output::agent` has completed and queued `deliver`; cancel now before
        // the registry executes `Post::Delivered`.
        let deliver = deliver_rx.recv().unwrap();
        job.cancel.store(true, Ordering::Release);
        assert!(
            !deliver(),
            "cancelled delivery must return false so known.told/given stay uncommitted"
        );
        job.join();

        assert!(matches!(
            mailbox.try_recv(),
            Ok(Mail::Input(Input::Ran { call, ran: Err(error) }))
                if call == "c3" && error == Error::CANCELLED
        ));
    }
}
