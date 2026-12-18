//! Child calls are answered in the registry, never by blocking a worker thread.
use super::{Job, Registry, Settings, output};
use crate::{
    actor::Handle,
    registry::{
        Post,
        agents::{Ask, Reply, Sent},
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

/// Uses a short preparation thread for bounded input reads; the callback owns the result.
pub(super) fn start(
    settings: Arc<Settings>,
    registry: &Registry,
    mut call: AgentCall,
    _number: usize,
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
                AgentAction::Stop { .. } => (None, None),
            };
            let ask = loaded(&settings, &mut call, &loads)
                .and_then(|attachment| ask(&call, grant, model, effort, attachment));
            let work_flag = flag.clone();
            let call_id = call.tool_call_id.clone();
            let reply: Reply = Box::new(move |given| {
                if cancel::check(&work_flag).is_err() {
                    let _ = terminal.send(Err(Error::CANCELLED.into()));
                    return;
                }
                let message = catch_unwind(AssertUnwindSafe(|| {
                    output::agent(&settings, call_id.clone(), started, given)
                }))
                .unwrap_or_else(|_| {
                    output::agent(
                        &settings,
                        call_id.clone(),
                        started,
                        Err("WorkerPanicked".into()),
                    )
                });
                let _ = terminal.send(Ok(message));
            });
            match ask {
                Err(error) => reply(Err(error)),
                Ok(ask) => {
                    if cancel::check(&flag).is_err() {
                        reply(Err(Error::CANCELLED.into()));
                        return;
                    }
                    let _ = inbox.send(Post::Agent { parent, ask, reply });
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
            Ok(Ask::Send(Box::new(Sent {
                name: name.clone(),
                profile,
                model,
                effort,
                prompt: prompt.clone(),
                directory: call.directory.clone(),
                dispatch: call.dispatch.clone().ok_or("MissingDispatch")?,
                grant,
                attachment,
            })))
        }
        AgentAction::Stop { name } => Ok(Ask::Stop { name: name.clone() }),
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
    use std::sync::Mutex;

    /// A registry that drops a callback still gives its parent exactly one
    /// terminal input.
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
        let servers = Arc::new(lh_host::mcp::Servers::configured(clock.clone(), &config));
        Arc::new(Settings {
            servers,
            config,
            model: None,
            clock,
            directory: path.into(),
            key: String::new(),
            affinity: Mutex::new(None),
            limits: crate::workers::limits::Runs::default(),
        })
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

    fn send_call(id: &str, profile: Option<&str>, dispatch: bool) -> AgentCall {
        AgentCall {
            tool_call_id: id.into(),
            arguments: lh_core::conversation::AgentArguments {
                action: AgentAction::Send {
                    name: "audit".into(),
                    profile: profile.map(str::to_owned),
                    prompt: "look at it".into(),
                    attach: None,
                },
            },
            dispatch: dispatch.then(|| lh_core::record::Dispatch {
                turn: 1,
                tool_call_id: id.into(),
                parent_bytes: 12,
            }),
            directory: std::path::PathBuf::new(),
            agent_model: None,
            agent_effort: None,
        }
    }

    fn stop_call(id: &str) -> AgentCall {
        AgentCall {
            tool_call_id: id.into(),
            arguments: lh_core::conversation::AgentArguments {
                action: AgentAction::Stop {
                    name: "audit".into(),
                },
            },
            dispatch: None,
            directory: std::path::PathBuf::new(),
            agent_model: None,
            agent_effort: None,
        }
    }

    #[test]
    fn a_child_runs_the_profile_the_parents_name_shadows() {
        let Ask::Send(sent) = ask(
            &send_call("c1", Some("builder"), true),
            shadowing(),
            None,
            None,
            None,
        )
        .unwrap() else {
            panic!("a send stays a send");
        };

        assert_eq!(
            (sent.name.as_str(), sent.profile.as_str()),
            ("audit", "reviewer")
        );

        // A plain name runs the profile of its own name.
        let plain = Grant::root(
            lh_core::grant::Tree::default(),
            lh_core::grant::Layer {
                profile: "lead".into(),
                agents: ["reviewer".into()].into_iter().collect(),
                ..Default::default()
            },
        );
        let Ask::Send(sent) = ask(
            &send_call("c2", Some("reviewer"), true),
            Arc::new(plain),
            None,
            None,
            None,
        )
        .unwrap() else {
            panic!("a send stays a send");
        };
        assert_eq!(sent.profile, "reviewer");
    }

    #[test]
    fn a_stop_asks_the_registry_to_stop_the_child() {
        let Ask::Stop { name } = ask(&stop_call("c3"), shadowing(), None, None, None).unwrap()
        else {
            panic!("a stop stays a stop");
        };
        assert_eq!(name, "audit");
    }

    #[test]
    fn a_send_reaches_the_registry_and_its_reply_answers_once() {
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
            send_call("c4", Some("builder"), true),
            1,
            Vec::new(),
            shadowing(),
            back,
        )
        .unwrap();

        let Post::Agent { parent, ask, reply } = posts.recv().unwrap() else {
            panic!("expected Post::Agent");
        };
        assert_eq!(parent, "root");
        assert!(matches!(
            ask,
            Ask::Send(ref sent) if sent.name == "audit" && sent.profile == "reviewer"
        ));

        reply(Ok("full child output".into()));
        let Mail::Input(Input::Ran {
            call,
            ran: Ok(message),
        }) = mailbox.recv().unwrap()
        else {
            panic!("the call ended with its answer");
        };
        assert_eq!(call, "c4");
        assert_eq!(message.result.as_ref().unwrap().exit_code, Some(0));
        assert_eq!(message.content.as_deref(), Some("full child output"));
        job.join();
    }

    #[test]
    fn a_stop_reaches_the_registry_without_a_dispatch() {
        let dir = lh_testkit::tempdir();
        let (inbox, posts) = std::sync::mpsc::channel();
        let (back, mailbox) = actor::mailbox();
        let registry = Registry {
            parent: "root/child".into(),
            inbox,
        };
        let job = start(
            test_settings(dir.path()),
            &registry,
            stop_call("c5"),
            1,
            Vec::new(),
            shadowing(),
            back,
        )
        .unwrap();

        let Post::Agent { parent, ask, reply } = posts.recv().unwrap() else {
            panic!("expected Post::Agent");
        };
        assert_eq!(parent, "root/child");
        assert!(matches!(ask, Ask::Stop { ref name } if name == "audit"));

        reply(Ok("stopped".into()));
        let Mail::Input(Input::Ran {
            call,
            ran: Ok(message),
        }) = mailbox.recv().unwrap()
        else {
            panic!("the stop ended with its answer");
        };
        assert_eq!(call, "c5");
        assert_eq!(message.content.as_deref(), Some("stopped"));
        job.join();
    }

    #[test]
    fn a_missing_dispatch_answers_with_an_error_message() {
        let dir = lh_testkit::tempdir();
        let (inbox, _posts) = std::sync::mpsc::channel();
        let (back, mailbox) = actor::mailbox();
        let registry = Registry {
            parent: "root".into(),
            inbox,
        };
        let job = start(
            test_settings(dir.path()),
            &registry,
            send_call("c6", Some("builder"), false),
            1,
            Vec::new(),
            shadowing(),
            back,
        )
        .unwrap();

        let Mail::Input(Input::Ran {
            call,
            ran: Ok(message),
        }) = mailbox.recv().unwrap()
        else {
            panic!("the call ended with an error result");
        };
        assert_eq!(call, "c6");
        assert_eq!(message.result.as_ref().unwrap().exit_code, Some(1));
        assert_eq!(message.content.as_deref(), Some("MissingDispatch"));
        job.join();
    }

    #[test]
    fn a_cancelled_reply_answers_cancelled_and_not_the_answer() {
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
            send_call("c7", Some("builder"), true),
            1,
            Vec::new(),
            shadowing(),
            back,
        )
        .unwrap();

        let Post::Agent { reply, .. } = posts.recv().unwrap() else {
            panic!("expected Post::Agent");
        };
        job.cancel.store(true, Ordering::Release);
        reply(Ok("ignored".into()));

        let Mail::Input(Input::Ran {
            call,
            ran: Err(error),
        }) = mailbox.recv().unwrap()
        else {
            panic!("the cancelled call ended as cancelled");
        };
        assert_eq!(call, "c7");
        assert_eq!(error, lh_core::error::Error::CANCELLED);
        job.join();
    }
}
