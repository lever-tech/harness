//! Settings transitions use values, including the crash prefixes.
use super::common::*;
use lh_core::time::Wall;
use lh_core::tool::Builtin;
use lh_core::{
    argv::{Argv, InputMode, LAUNCHER_LIMIT, Shell},
    conversation::{Assistant, Call, PROMPT_LIMIT, Role},
    model::{Effort, Wire},
    record::{Settings, Switch},
};
use lh_session::{
    fold::State,
    history::{History, Kind},
    machine::{Effect, Input, Machine, settings::SettingsChange},
    record::Record,
};
use std::{collections::BTreeMap, sync::Arc};

fn change(session: &mut Session, change: SettingsChange) {
    session.feed(Input::Settings {
        change: Box::new(change),
    });
}

fn named(name: &str) -> SettingsChange {
    SettingsChange {
        name: Some(Some(name.into())),
        ..SettingsChange::default()
    }
}

fn effort(effort: Option<Effort>) -> SettingsChange {
    SettingsChange {
        effort: Some(effort),
        ..SettingsChange::default()
    }
}

fn shell(program: &str) -> Argv {
    Argv::try_from(vec![program.into(), "-c".into()]).unwrap()
}

/// A shell named `name`, running through `program -c` in the directory the
/// session began in, taking the command as its last argument.
fn named_shell(name: &str, program: &str) -> Shell {
    Shell {
        name: name.into(),
        launcher: shell(program),
        cwd: None,
        input: InputMode::Arg,
        env: BTreeMap::new(),
    }
}

/// The session's one shell, running through `program -c`.
fn shells(program: &str) -> Vec<Shell> {
    vec![named_shell("shell", program)]
}

fn settings(session: &Session) -> &Settings {
    session.machine.state().settings().unwrap()
}

fn refused(session: &mut Session, name: &str) {
    let index = session
        .effects
        .iter()
        .position(|effect| matches!(effect, Effect::Refused { .. }));
    let Effect::Refused(error) = session.effects.remove(index.unwrap()) else {
        unreachable!()
    };
    assert_eq!(error.name(), name);
    assert!(session.machine.fault().is_none());
}

#[test]
fn idle_changes_append_only_differences_then_fence_even_on_reissue() {
    let mut session = Session::new(auto());
    change(&mut session, SettingsChange::default());
    assert_eq!(session.log.len(), OPENING);
    assert!(matches!(session.effects.pop(), Some(Effect::Sync)));

    let patch = SettingsChange {
        name: Some(Some("named".into())),
        effort: Some(Some(Effort::High)),
        shells: Some(shells("bash")),
        ..SettingsChange::default()
    };
    change(&mut session, patch.clone());
    assert_eq!(session.kinds(), ["settings"]);
    assert_eq!(
        session.machine.state().shell("shell"),
        Some(&named_shell("shell", "bash"))
    );
    assert!(matches!(session.effects.pop(), Some(Effect::Sync)));

    let end = session.log.len();
    session.effects.clear();
    change(&mut session, patch);
    assert_eq!(session.log.len(), end);
    assert!(matches!(session.effects.as_slice(), [Effect::Sync]));

    change(
        &mut session,
        SettingsChange {
            name: Some(None),
            effort: Some(None),
            shells: Some(shells("sh")),
            ..SettingsChange::default()
        },
    );
    assert_eq!(settings(&session).name, None);
    assert_eq!(settings(&session).effort, None);
    assert_eq!(session.machine.state().glance().effort, None);
    assert_eq!(
        session.machine.state().shell("shell"),
        Some(&named_shell("shell", "sh"))
    );
}

#[test]
fn busy_refuses_unresolved_fields_atomically_without_partially_taking_name() {
    let changes = [
        SettingsChange {
            profile: Some("other".into()),
            ..named("not-taken")
        },
        SettingsChange {
            shell: Some(("shell".into(), vec!["bash".into()])),
            ..named("not-taken")
        },
    ];

    for patch in changes {
        let mut session = Session::new(auto());
        session.prompt("busy");
        let end = session.log.len();
        change(&mut session, patch);
        refused(&mut session, "InvalidSettings");
        assert_eq!(session.log.len(), end);
        assert!(!session.machine.settings_pending());
        session.reply(answer("done"));
        assert!(session.machine.state().settings().is_none());
    }
}

#[test]
fn deferred_fields_merge_last_touched_value_and_apply_after_every_outcome() {
    for ending in ["completed", "cancelled", "failed"] {
        let mut session = Session::new(auto());
        change(
            &mut session,
            SettingsChange {
                shells: Some(shells("bash")),
                ..named("before")
            },
        );
        session.prompt("busy");

        // Name applies immediately while busy and never sets pending_settings.
        change(&mut session, named("first"));
        assert_eq!(settings(&session).name.as_deref(), Some("first"));
        assert!(!session.machine.settings_pending());
        assert!(session.machine.runtime().pending.is_empty());

        // Execution-affecting fields defer and merge last-touched values.
        let after_first_name = session.log.len();
        change(&mut session, effort(Some(Effort::High)));
        assert_eq!(session.log.len(), after_first_name);
        assert!(session.machine.settings_pending());
        assert_eq!(
            session.machine.runtime().pending.effort,
            Some(Some(Effort::High))
        );

        change(&mut session, named("last"));
        assert_eq!(settings(&session).name.as_deref(), Some("last"));
        assert_eq!(
            session.machine.runtime().pending.effort,
            Some(Some(Effort::High))
        );

        let after_last_name = session.log.len();
        change(&mut session, effort(Some(Effort::Low)));
        assert_eq!(session.log.len(), after_last_name);
        assert!(session.machine.settings_pending());
        assert_eq!(
            session.machine.runtime().pending.effort,
            Some(Some(Effort::Low))
        );

        match ending {
            "completed" => session.reply(answer("done")),
            "cancelled" => {
                session.feed(Input::Stop);
                session.reply(cancelled(""));
            }
            _ => session.reply(failed("HttpStatus", 400)),
        }

        let kinds = session.kinds();
        assert_eq!(
            &kinds[kinds.len() - 2..],
            [format!("done:{ending}"), "settings".into()]
        );
        assert_eq!(settings(&session).name.as_deref(), Some("last"));
        assert_eq!(settings(&session).effort, Some(Effort::Low));
        assert_eq!(session.machine.state().glance().effort, Some(Effort::Low));
        assert_eq!(
            session.machine.state().shell("shell"),
            Some(&named_shell("shell", "bash"))
        );
        assert!(!session.machine.settings_pending());
        assert!(session.machine.runtime().pending.is_empty());
    }
}

#[test]
fn deferred_clears_are_changes_not_missing_fields() {
    let mut session = Session::new(auto());
    change(
        &mut session,
        SettingsChange {
            effort: Some(Some(Effort::High)),
            ..named("before")
        },
    );
    session.prompt("busy");
    change(
        &mut session,
        SettingsChange {
            name: Some(None),
            effort: Some(None),
            ..SettingsChange::default()
        },
    );
    session.reply(answer("done"));
    assert_eq!(settings(&session).name, None);
    assert_eq!(settings(&session).effort, None);
    assert_eq!(session.machine.state().glance().effort, None);
}

#[test]
fn an_effort_is_one_the_profile_offers() {
    let config = lh_session::machine::Config {
        efforts: Some(vec![Effort::Low, Effort::High]),
        ..auto()
    };
    let mut session = Session::new(config);
    let end = session.log.len();

    // The wire would take it; the profile does not offer it.
    change(&mut session, effort(Some(Effort::Medium)));
    refused(&mut session, "InvalidEffort");
    assert_eq!(session.log.len(), end);

    change(&mut session, effort(Some(Effort::High)));
    assert_eq!(settings(&session).effort, Some(Effort::High));
    assert_eq!(session.machine.state().glance().effort, Some(Effort::High));
}

#[test]
fn bad_changes_refuse_atomically_and_do_not_replace_pending_intent() {
    let mut session = Session::new(auto());
    let mut frame = session.machine.state().frame().unwrap().clone();
    frame.wire = Wire::AnthropicMessages;
    change(
        &mut session,
        SettingsChange {
            frame: Some(frame),
            ..SettingsChange::default()
        },
    );
    session.prompt("busy");
    change(&mut session, named("kept"));
    let end = session.log.len();

    for (patch, error) in [
        (named("bad\nname"), "InvalidName"),
        (named(&"n".repeat(65)), "InvalidName"),
        (
            SettingsChange {
                effort: Some(Some(Effort::Disabled)),
                ..named("lost")
            },
            "InvalidEffort",
        ),
    ] {
        change(&mut session, patch);
        refused(&mut session, error);
        assert_eq!(session.log.len(), end);
    }

    session.reply(answer("done"));
    assert_eq!(settings(&session).name.as_deref(), Some("kept"));
    assert_eq!(settings(&session).effort, None);
}

#[test]
fn invalid_idle_settings_and_frames_never_append_a_partial_transaction() {
    let mut session = Session::new(auto());
    let original = session.machine.state().frame().unwrap().clone();
    let mut invalid = original.clone();
    invalid.instructions = "x".repeat(PROMPT_LIMIT + 1);
    let mut unsupported = original;
    unsupported.wire = Wire::AnthropicMessages;

    for (patch, error) in [
        (
            SettingsChange {
                profile: Some("other".into()),
                ..named("lost")
            },
            "InvalidSettings",
        ),
        (
            SettingsChange {
                shells: Some(shells(&"s".repeat(LAUNCHER_LIMIT + 1))),
                ..named("lost")
            },
            "InvalidSettings",
        ),
        (
            SettingsChange {
                frame: Some(invalid),
                ..named("lost")
            },
            "InvalidRecord",
        ),
        (
            SettingsChange {
                frame: Some(unsupported),
                effort: Some(Some(Effort::Disabled)),
                ..named("lost")
            },
            "InvalidEffort",
        ),
    ] {
        change(&mut session, patch);
        refused(&mut session, error);
        assert_eq!(session.log.len(), OPENING);
    }
}

#[test]
fn an_idle_profile_installs_resolved_frame_and_policy_together() {
    let mut initial = auto();
    initial.grant.tree.attended = false;
    let mut session = Session::new(initial);
    let mut frame = session.machine.state().frame().unwrap().clone();
    frame.model = "other-model".into();
    let mut config = config(serde_json::json!({}));
    config.grant.own.profile = "other".into();
    config.grant.tree.attended = false;
    change(
        &mut session,
        SettingsChange {
            profile: Some("other".into()),
            frame: Some(frame),
            config: Some(config),
            ..SettingsChange::default()
        },
    );
    assert_eq!(settings(&session).profile, "other");
    session.prompt("hello");
    let (id, request) = session.request_body();
    assert_eq!(request.frame.model, "other-model");
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(calls(&[("c1", "ls")])),
    });
    assert!(!session.runs("c1"));
    assert_eq!(
        outcome(&session),
        lh_session::record::Outcome::ApprovalRequired
    );
}

#[test]
fn recovery_uses_each_durable_prefix_not_unrecorded_intent() {
    let mut session = Session::new(auto());
    change(
        &mut session,
        SettingsChange {
            effort: Some(Some(Effort::High)),
            ..named("saved")
        },
    );

    assert_eq!(session.log.len(), OPENING + 1);
    for prefix in OPENING..=OPENING + 1 {
        let state = State::replay(&session.log[..prefix]).unwrap();
        let (mut machine, first) = Machine::new(auto(), state).unwrap();
        assert!(first.is_empty(), "the grant is in every prefix");
        assert!(machine.recover(session.now()).is_empty());
        assert!(!machine.settings_pending());
        assert_eq!(machine.state().settings().is_some(), prefix > OPENING);
        assert_eq!(
            machine.state().glance().effort,
            if prefix == OPENING + 1 {
                Some(Effort::High)
            } else {
                None
            }
        );
    }

    session.prompt("busy");
    change(&mut session, effort(Some(Effort::Low)));
    let mut recovered = Session::resumed(auto(), session.log.clone());
    let effects = recovered.machine.recover(recovered.now());
    recovered.take(effects);
    assert_eq!(settings(&recovered).name.as_deref(), Some("saved"));
    assert_eq!(settings(&recovered).effort, Some(Effort::High));
    assert!(!recovered.machine.settings_pending());
    assert!(matches!(recovered.log.last(), Some(Record::Done(_))));
}

#[test]
fn name_and_effort_wait_in_every_busy_stage_and_fence_after_done() {
    use lh_core::{conversation::End, policy::Action};
    use lh_session::machine::Ruling;

    for stage in [
        "request", "consult", "approval", "run", "stopping", "summary",
    ] {
        let cfg = match stage {
            "consult" => config(serde_json::json!({"shell": ["judge"]})),
            "approval" => config(serde_json::json!({})),
            "summary" => lh_session::machine::Config {
                compact_threshold: Some(1),
                compaction: lh_core::compaction::Policy {
                    tail_tokens: 0,
                    ..lh_core::compaction::Policy::default()
                },
                ..auto()
            },
            _ => auto(),
        };
        let mut session = Session::new(cfg);
        session.prompt("busy");
        match stage {
            "retry" => session.reply(failed("HttpStatus", 503)),
            "consult" | "approval" | "run" => session.reply(calls(&[("c1", "ls")])),
            "stopping" => session.feed(Input::Stop),
            _ => {}
        }

        let end = session.log.len();
        change(
            &mut session,
            SettingsChange {
                effort: Some(Some(Effort::High)),
                ..named("after")
            },
        );
        // Name applies immediately even mid-turn; effort stays deferred.
        assert_eq!(session.log.len(), end + 1, "{stage}");
        assert!(session.machine.settings_pending(), "{stage}");
        assert_eq!(settings(&session).name.as_deref(), Some("after"), "{stage}");
        assert_eq!(settings(&session).effort, None, "{stage}");
        assert_eq!(
            session.machine.runtime().pending.effort,
            Some(Some(Effort::High)),
            "{stage}"
        );

        session.effects.clear();
        session.feed(Input::Stop);
        match stage {
            "consult" => session.feed(Input::Ruled {
                call: "c1".into(),
                ruling: Ok(Ruling {
                    action: Action::Allow,
                    why: None,
                }),
            }),
            "run" => session.ran("c1", End::Cancelled { exit: None }),
            "request" | "stopping" | "summary" => session.feed(Input::Replied {
                request: 1,
                exchange: Box::new(cancelled("")),
            }),
            _ => {}
        }

        assert_eq!(settings(&session).name.as_deref(), Some("after"), "{stage}");
        assert!(!session.machine.settings_pending(), "{stage}");
        let kinds = session.kinds();
        assert_eq!(
            &kinds[kinds.len() - 2..],
            ["done:cancelled", "settings"],
            "{stage}"
        );
        assert!(
            matches!(session.effects.last(), Some(Effect::Sync)),
            "{stage}"
        );
    }
}

#[test]
fn effort_profile_and_shells_apply_on_the_next_request_mid_turn() {
    use lh_core::conversation::End;

    let mut session = Session::new(auto());
    session.prompt("busy");

    // Change effort, profile, and shells while the first request is in flight.
    let mut frame = session.machine.state().frame().unwrap().clone();
    frame.model = "next-model".into();
    let mut next_config = auto();
    next_config.grant.own.profile = "next".into();
    change(
        &mut session,
        SettingsChange {
            profile: Some("next".into()),
            effort: Some(Some(Effort::High)),
            shells: Some(shells("bash")),
            frame: Some(frame),
            config: Some(next_config),
            ..named("mid-turn")
        },
    );
    assert!(session.machine.settings_pending());

    // Calls from the first reply still run before the next step settles settings.
    session.reply(calls(&[("c1", "ls")]));
    assert!(session.machine.settings_pending());

    session.effects.clear();
    session.ran("c1", End::exited(0));

    // Settings commit, Effect::Adopt fires before Effect::Request, and the
    // very next request in the same turn carries the new model, effort, and note.
    let adopt_pos = session
        .effects
        .iter()
        .position(|effect| matches!(effect, Effect::Adopt))
        .expect("profile switch emits Effect::Adopt");
    let req_pos = session
        .effects
        .iter()
        .position(|effect| matches!(effect, Effect::Request { .. }))
        .expect("step sends next request");
    assert!(adopt_pos < req_pos, "Adopt must precede the next Request");

    let (id, request) = session.request_body();
    assert_eq!(request.effort, Some(Effort::High));
    assert_eq!(request.frame.model, "next-model");
    assert!(!session.machine.settings_pending());
    assert_eq!(settings(&session).name.as_deref(), Some("mid-turn"));
    assert_eq!(
        session.machine.state().shell("shell"),
        Some(&named_shell("shell", "bash"))
    );

    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(answer("done")),
    });
    assert!(session.machine.is_idle());
}

#[test]
fn backoff_reply_applies_settings_immediately_and_delivers_queued_prompt_on_retry() {
    let mut session = Session::new(auto());
    session.prompt("first");
    session.reply(failed("HttpStatus", 503));

    // In reply backoff, settings apply immediately.
    change(&mut session, effort(Some(Effort::High)));
    assert!(!session.machine.settings_pending());
    assert_eq!(settings(&session).effort, Some(Effort::High));

    // A queued prompt during backoff enters the retry request.
    session.prompt("follow up");
    let due = session.machine.deadline().unwrap();
    session.pass(due.since(session.now().at));
    session.feed(Input::Tick);
    let (_, request) = session.request_body();
    assert_eq!(request.effort, Some(Effort::High));
    assert!(
        request
            .messages
            .iter()
            .any(|msg| msg.content() == Some("follow up")),
        "queued prompt must be delivered on retry"
    );
}

#[test]
fn what_the_agents_run_with_waits_for_the_turn_and_is_then_in_force() {
    let mut session = Session::new(auto());
    session.prompt("busy");
    change(
        &mut session,
        SettingsChange {
            agent_model: Some("small".into()),
            agent_effort: Some(Some(Effort::Low)),
            agent_max: Some(Some(4)),
            ..SettingsChange::default()
        },
    );
    assert!(session.machine.settings_pending());
    // One of them asked again replaces only itself.
    change(
        &mut session,
        SettingsChange {
            agent_max: Some(Some(2)),
            ..SettingsChange::default()
        },
    );
    let pending = session.machine.runtime().pending;
    assert_eq!(pending.agent_model.as_deref(), Some("small"));
    assert_eq!(pending.agent_effort, Some(Some(Effort::Low)));
    assert_eq!(pending.agent_max, Some(Some(2)));

    session.reply(answer("done"));
    let settings = settings(&session);
    assert_eq!(settings.agent_model.as_deref(), Some("small"));
    assert_eq!(settings.agent_effort, Some(Effort::Low));
    assert_eq!(settings.agent_max, Some(2));
    assert!(!session.machine.settings_pending());
}

#[test]
fn valid_limits_are_taken_and_mismatched_resolved_profile_is_refused() {
    let mut session = Session::new(auto());
    change(&mut session, named(&"n".repeat(64)));
    assert_eq!(settings(&session).name.as_ref().unwrap().len(), 64);
    let mut frame = session.machine.state().frame().unwrap().clone();
    frame.instructions = "x".repeat(PROMPT_LIMIT);
    change(
        &mut session,
        SettingsChange {
            frame: Some(frame.clone()),
            ..SettingsChange::default()
        },
    );
    assert_eq!(
        session.machine.state().frame().unwrap().instructions.len(),
        PROMPT_LIMIT
    );

    let end = session.log.len();
    change(
        &mut session,
        SettingsChange {
            profile: Some("other".into()),
            config: Some(auto()),
            frame: Some(frame),
            ..SettingsChange::default()
        },
    );
    refused(&mut session, "InvalidSettings");
    assert_eq!(session.log.len(), end);
}

#[test]
fn no_description_names_the_shell_and_a_command_runs_through_the_one_in_force() {
    let mut session = Session::new(auto());
    let frame = session.machine.state().frame().unwrap().clone();

    session.prompt("first");
    let (id, request) = session.request_body();
    assert_eq!(request.frame, frame);
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(answer("done")),
    });

    // Only the settings change: the frame is as the profile gave it, and
    // so is what a request sends of it.
    let end = session.log.len();
    change(
        &mut session,
        SettingsChange {
            shells: Some(shells("bash")),
            ..SettingsChange::default()
        },
    );
    let written: Vec<String> = session.log[end..].iter().map(kind).collect();
    assert_eq!(written, ["settings"]);
    assert_eq!(session.machine.state().frame(), Some(&frame));
    assert_eq!(session.machine.state().glance().shells, shells("bash"));

    session.prompt("second");
    let (id, request) = session.request_body();
    assert_eq!(request.frame, frame);

    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(calls(&[("c1", "ls")])),
    });
    let ran = session.effects.iter().find_map(|effect| match effect {
        Effect::Run(job) => Some(job.request.clone()),
        _ => None,
    });
    let Some(lh_session::machine::ToolRequest::Shell(call)) = ran else {
        panic!("a command runs");
    };
    assert_eq!(call.shell, shell("bash"));
}

/// What the model reads of the conversation's user messages, in order:
/// the notes too.
fn prompts(session: &Session) -> Vec<String> {
    let context = session.machine.state().context();
    let users = context
        .iter()
        .filter(|slot| slot.message.role() == Role::User);

    users
        .map(|slot| slot.message.content().unwrap().to_owned())
        .collect()
}

/// What a conversation is told where it begins, of a session whose one
/// shell shows itself as `shown`, and whose grant holds no server and no
/// profile.
fn begun(shown: &str) -> String {
    format!(
        "[`shell`: commands run as the last argument of `{shown}`]\n\
         [`mcp` servers: none]\n\
         [`agent` profiles: none]"
    )
}

/// A shell running through `sh -c`, in `cwd`, taking its command where
/// `input` says and with the variables `env` adds.
fn running(cwd: Option<&str>, input: InputMode, env: &[(&str, &str)]) -> Vec<Shell> {
    let env = (env.iter())
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();

    vec![Shell {
        name: "shell".into(),
        launcher: shell("sh"),
        cwd: cwd.map(Into::into),
        input,
        env,
    }]
}

fn launched(session: &mut Session, program: &str) {
    let shell = SettingsChange {
        shells: Some(shells(program)),
        ..SettingsChange::default()
    };

    change(session, shell);
}

#[test]
fn a_conversation_is_told_what_it_works_with_where_it_begins_and_what_changed_once() {
    let mut session = Session::new(auto());

    // A change before anything was said is no change to the model: the
    // first words are of what is in force.
    launched(&mut session, "bash");
    session.prompt("first");
    session.reply(answer("done"));
    assert_eq!(prompts(&session), [&begun("bash -c"), "first"]);

    // Changed and changed back, the model is where it was.
    launched(&mut session, "sh");
    launched(&mut session, "bash");
    session.prompt("second");
    session.reply(answer("done"));
    assert_eq!(prompts(&session).len(), 3);

    // Changed twice: from the one it was told to the one in force.
    launched(&mut session, "sh");
    launched(&mut session, "zsh");
    session.prompt("third");
    let note = "[the tool `shell` changed: commands ran as the last argument of `bash -c` \
                until now, and run as the last argument of `zsh -c` from now on]";
    assert_eq!(prompts(&session)[3..], [note, "third"]);
    session.reply(answer("done"));

    // Once: the turn after says nothing of it.
    session.prompt("fourth");
    session.reply(answer("done"));
    assert_eq!(prompts(&session).len(), 6);

    // Nobody sent the notes, and the log alone says all of it.
    let noted = session.log.iter().filter(|record| kind(record) == "note");
    assert_eq!(noted.count(), 2);

    let replayed = State::replay(&session.log).unwrap();
    assert_eq!(replayed.note(), None);

    let records: Vec<_> = session.log.iter().cloned().map(Arc::new).collect();
    let history = History::of(0, &records);
    let kinds = |kind: fn(&Kind) -> bool| {
        let turns = history.nodes().iter();

        turns
            .flat_map(|turn| &turn.children)
            .filter(|node| kind(&node.kind))
            .count()
    };
    // The notes are the model's: what a person reads holds the four
    // prompts and their answers, and nothing in between.
    assert_eq!(kinds(|kind| matches!(kind, Kind::User(_))), 4);
    assert_eq!(kinds(|kind| matches!(kind, Kind::Text(_))), 4);
    assert_eq!(kinds(|_| true), 8);
}

/// A session of two shells: `shell` through `sh -c`, `db` through `psql -c`.
fn two() -> Session {
    let mut log = opening();
    let Record::Session(header) = &mut log[0] else {
        panic!("the session comes first");
    };
    header.shells.push(named_shell("db", "psql"));
    let Record::Frame(frame) = &mut log[1] else {
        panic!("the frame comes second");
    };
    frame.tools.insert(1, serde_json::json!({"name": "db"}));

    Session::resumed(auto(), log)
}

fn both(sh: &str, db: &str) -> Vec<Shell> {
    vec![named_shell("shell", sh), named_shell("db", db)]
}

#[test]
fn each_changed_shell_is_said_by_its_name_and_only_the_host_runs_a_line() {
    let mut session = two();
    let asked = |shells: Option<Vec<Shell>>| SettingsChange {
        shell: Some(("db".into(), vec!["test".into()])),
        shells,
        ..SettingsChange::default()
    };

    session.prompt("first");
    session.reply(answer("done"));
    let begun = prompts(&session).remove(0);
    let lines: Vec<_> = begun.lines().collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(
        lines[1],
        "[`db`: commands run as the last argument of `psql -c`]"
    );

    // Where a shell runs is the host's to find: a change that only names
    // the shell is one nobody resolved.
    let end = session.log.len();
    change(&mut session, asked(None));
    refused(&mut session, "InvalidSettings");
    assert_eq!(session.log.len(), end);

    // The shell that did not change is not spoken of.
    change(&mut session, asked(Some(both("sh", "pgcli"))));
    assert_eq!(
        session.machine.state().shell("db"),
        Some(&named_shell("db", "pgcli"))
    );
    assert_eq!(
        session.machine.state().shell("shell"),
        Some(&named_shell("shell", "sh"))
    );
    session.prompt("second");
    let one = "[the tool `db` changed: commands ran as the last argument of `psql -c` \
               until now, and run as the last argument of `pgcli -c` from now on]";
    assert_eq!(prompts(&session)[2..], [one, "second"]);
    session.reply(answer("done"));

    // Two that changed are two lines of the one note, in the frame's order.
    change(&mut session, asked(Some(both("bash", "psql"))));
    session.prompt("third");
    let said = prompts(&session);
    let lines: Vec<_> = said[4].lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].starts_with("[the tool `shell` changed: "));
    assert!(lines[1].starts_with("[the tool `db` changed: "));

    // Two shells are two names, each with a launcher a session can keep.
    session.reply(answer("done"));
    let twice = vec![shells("sh").remove(0), shells("bash").remove(0)];
    change(&mut session, asked(Some(twice)));
    refused(&mut session, "InvalidSettings");
}

#[test]
fn a_shell_the_profile_dropped_and_has_again_is_said_against_what_was_said_of_it() {
    let mut session = two();
    let with = session.machine.state().frame().unwrap().clone();
    let mut without = with.clone();
    without.tools.remove(1);
    let reframed = |frame: &lh_core::record::Frame, shells: Vec<Shell>| SettingsChange {
        frame: Some(frame.clone()),
        shells: Some(shells),
        ..SettingsChange::default()
    };

    session.prompt("first");
    session.reply(answer("done"));

    // A tool that is offered no longer is not spoken of: the frame says so.
    change(&mut session, reframed(&without, shells("sh")));
    session.prompt("second");
    session.reply(answer("done"));
    assert_eq!(prompts(&session).len(), 3);

    // It is back, through something else than the conversation says.
    change(&mut session, reframed(&with, both("sh", "pgcli")));
    session.prompt("third");
    let note = "[the tool `db` changed: commands ran as the last argument of `psql -c` \
                until now, and run as the last argument of `pgcli -c` from now on]";
    assert_eq!(prompts(&session)[3..], [note, "third"]);
}

#[test]
fn a_profile_read_again_is_the_lines_it_differs_by_and_none_waits_for_an_input() {
    let session = two();
    let now = session.now();
    let mut frame = session.machine.state().frame().unwrap().clone();
    frame.tools.remove(1);
    let said = BTreeMap::from([("review".to_owned(), "reads".to_owned())]);
    let reread = |machine: Machine| {
        machine
            .reprofiled(frame.clone(), None, shells("sh"), said.clone())
            .unwrap()
    };

    // The frame, the shells and what is said of the agents each differ.
    let (machine, lines) = reread(session.machine);
    let kinds: Vec<_> = lines
        .iter()
        .map(|effect| match effect {
            Effect::Append(record) => match **record {
                Record::Frame(_) => "frame",
                Record::Settings(_) => "settings",
                _ => "other",
            },
            Effect::Sync => "sync",
            _ => "other",
        })
        .collect();
    // Each is written and synced by itself, the session's first settings
    // with the frame.
    let each = [
        "settings", "frame", "sync", "settings", "sync", "settings", "sync",
    ];
    assert_eq!(kinds, each);
    assert_eq!(machine.state().frame(), Some(&frame));
    assert_eq!(machine.state().shells(), shells("sh"));
    let settings = machine.state().settings().unwrap();
    assert_eq!(settings.agent_descriptions, said);

    // The same profile differs by nothing, and no line was left for an input.
    let (mut machine, lines) = reread(machine);
    assert!(lines.is_empty());
    let left = machine.handle(Input::Tick, now);
    assert!(
        !left
            .iter()
            .any(|effect| matches!(effect, Effect::Append(_)))
    );
}

#[test]
fn the_servers_and_profiles_said_are_those_the_grant_holds_and_a_change_is_said() {
    let held = |servers: &[&str], agents: &[&str]| {
        let mut config = auto();
        let own = &mut config.grant.own;

        own.servers = (servers.iter())
            .map(|name| ((*name).to_owned(), vec!["*".to_owned()]))
            .collect();
        own.agents = agents.iter().map(|name| (*name).to_owned()).collect();
        config
    };

    let mut session = Session::new(held(&["jira", "git"], &["dev"]));
    session.prompt("first");
    session.reply(answer("done"));
    assert_eq!(
        prompts(&session)[0],
        "[`shell`: commands run as the last argument of `sh -c`]\n\
         [`mcp` servers: git, jira]\n\
         [`agent` profiles: dev]"
    );

    // The session goes on with a grant that holds less and more.
    let frame = session.machine.state().frame().unwrap().clone();
    change(
        &mut session,
        SettingsChange {
            profile: Some("default".into()),
            frame: Some(frame),
            config: Some(held(&["git"], &["dev", "ops"])),
            ..SettingsChange::default()
        },
    );
    session.prompt("second");
    assert_eq!(
        prompts(&session)[2..],
        [
            "[`mcp` servers from now on: git]\n[`agent` profiles from now on: dev, ops]",
            "second"
        ]
    );
}

#[test]
fn a_shell_is_said_where_and_how_it_runs_and_any_change_of_that_is_said_too() {
    let moved = |session: &mut Session, shells: Vec<Shell>| {
        let asked = SettingsChange {
            shells: Some(shells),
            ..SettingsChange::default()
        };

        change(session, asked);
    };

    // Where the shell runs and where its commands go are said where the
    // conversation begins, as the shell shows itself.
    let mut session = Session::new(auto());
    moved(&mut session, running(Some("/srv"), InputMode::Stdin, &[]));
    session.prompt("first");
    session.reply(answer("done"));
    assert_eq!(
        prompts(&session),
        [
            "[`shell`: commands run on stdin of `sh -c (cwd: /srv)`]\n[`mcp` servers: none]\n[`agent` profiles: none]",
            "first"
        ]
    );

    // Moving it is a change, said from what was to what is.
    moved(
        &mut session,
        running(Some("/srv/app"), InputMode::Stdin, &[]),
    );
    session.prompt("second");
    let note = "[the tool `shell` changed: commands ran on stdin of \
                `sh -c (cwd: /srv)` until now, and run on stdin of \
                `sh -c (cwd: /srv/app)` from now on]";
    assert_eq!(prompts(&session)[2..], [note, "second"]);
    session.reply(answer("done"));

    // What it adds to the environment is said by name and never by value,
    // so that a shell changed in nothing else is noticed too.
    moved(
        &mut session,
        running(Some("/srv/app"), InputMode::Stdin, &[("PGDATABASE", "srv")]),
    );
    session.prompt("third");
    let note = "[the tool `shell` changed: commands ran on stdin of \
                `sh -c (cwd: /srv/app)` until now, and run on stdin of \
                `sh -c (cwd: /srv/app) (env: PGDATABASE)` \
                from now on]";
    assert_eq!(prompts(&session)[4..], [note, "third"]);

    // A value alone is not said, as the conversation would learn what the
    // variable holds: nothing of what it was told changes.
    session.reply(answer("done"));
    moved(
        &mut session,
        running(
            Some("/srv/app"),
            InputMode::Stdin,
            &[("PGDATABASE", "other")],
        ),
    );
    assert_eq!(session.machine.state().note(), None);
    assert_eq!(State::replay(&session.log).unwrap().note(), None);
}

#[test]
fn a_shell_changed_before_a_restart_is_still_said() {
    let mut session = Session::new(auto());

    session.prompt("first");
    session.reply(answer("done"));
    launched(&mut session, "bash");
    let note = session.machine.state().note().unwrap();
    assert!(note.starts_with("[the tool `shell` changed: "), "{note}");

    let mut session = Session::resumed(auto(), session.log);
    session.prompt("second");

    let said = prompts(&session);
    assert_eq!(said.len(), 4);
    assert_eq!(said[2], note);
}

#[test]
fn a_context_a_checkpoint_begins_says_what_the_messages_it_keeps_do_not() {
    let mut session = Session::new(auto());

    session.prompt("first");
    session.reply(answer("done"));
    launched(&mut session, "bash");
    session.prompt("second");
    session.reply(answer("done"));

    // All of it fits the tail, but for the note the conversation began
    // with: that one goes into the summary.
    session.feed(Input::Compact { focus: None });
    session.reply(answer("the summary"));

    // The note that says the shell changed is kept, and says what the
    // shell is: the checkpoint's own note says the rest, before the first
    // prompt.
    let moved = "[the tool `shell` changed: commands ran as the last argument of `sh -c` \
                 until now, and run as the last argument of `bash -c` from now on]";
    let rest = "[`mcp` servers: none]\n[`agent` profiles: none]";
    assert_eq!(prompts(&session), [rest, "first", moved, "second"]);

    // And the next turn has nothing to add, nor a reader of the log.
    assert_eq!(session.machine.state().note(), None);
    assert_eq!(State::replay(&session.log).unwrap().note(), None);

    // A shell changed after the checkpoint is said against the kept note.
    launched(&mut session, "zsh");
    let note = session.machine.state().note().unwrap();
    assert!(note.contains("`bash -c` until now"), "{note}");
}

fn switched(tool: Builtin, name: &str, on: bool) -> SettingsChange {
    let switch = Switch {
        tool,
        name: name.into(),
        on,
    };

    SettingsChange {
        switch: Some(switch),
        ..SettingsChange::default()
    }
}

#[test]
fn what_the_person_turned_off_is_not_there_for_this_conversation_and_its_grant_is_as_it_was() {
    let mut config = auto();
    let own = &mut config.grant.own;

    for server in ["jira", "slack"] {
        own.servers.insert(server.into(), vec!["*".into()]);
    }
    for profile in ["dev", "ops"] {
        own.agents.insert(profile.into());
    }

    let mut session = Session::new(config);
    let records = session.log.len();

    // Only what the grant holds is there to turn off, and of these two
    // tools alone: a switch of anything else is none, and nothing is
    // written of it.
    let shell = r#"{"tool":"shell","name":"shell","on":false}"#;
    assert!(serde_json::from_str::<Switch>(shell).is_err());
    for (tool, name) in [(Builtin::Mcp, "nosuch"), (Builtin::Agent, "jira")] {
        change(&mut session, switched(tool, name, false));
        refused(&mut session, "NotHeld");
    }
    assert_eq!(session.log.len(), records);

    // Turned off before anything was said, a thing was never there: the
    // conversation begins with what is left, and says nothing of the rest.
    change(&mut session, switched(Builtin::Mcp, "slack", false));
    change(&mut session, switched(Builtin::Agent, "ops", false));
    change(&mut session, switched(Builtin::Agent, "ops", false));
    assert_eq!(
        session.log.len(),
        records + 2,
        "the same again is no change"
    );

    session.prompt("first");
    assert_eq!(
        prompts(&session)[0],
        "[`shell`: commands run as the last argument of `sh -c`]\n\
         [`mcp` servers: jira]\n\
         [`agent` profiles: dev]"
    );

    // During a request, a switch defers until the next step, so calls from
    // this reply still see the grant as it stood when the model was asked.
    change(&mut session, switched(Builtin::Mcp, "jira", false));
    assert!(session.machine.settings_pending());

    // A call of what is off is answered as one of what the grant lacks.
    let call = |id: &str, tool: &str, arguments: serde_json::Value| {
        let mut call = Call::shell(id.into(), arguments.to_string());
        call.function.name = tool.into();

        call
    };
    let mut asks = Assistant::text(String::new());
    let helper =
        serde_json::json!({"action": "send", "name": "helper", "profile": "ops", "prompt": "go"});
    asks.tool_calls = vec![
        call("slack", "mcp", serde_json::json!({"server": "slack"})),
        call("ops", "agent", helper),
    ];
    session.reply(said(asks));

    let result = |id: &str| {
        let found = session.log.iter().find_map(|record| match record {
            Record::Message { message, .. } if message.tool_call_id() == Some(id) => {
                message.result()
            }
            _ => None,
        });

        why(found.unwrap()).unwrap().to_owned()
    };
    assert_eq!(
        result("slack"),
        "unknown server \"slack\"; the servers are jira"
    );
    assert_eq!(
        result("ops"),
        "profile \"ops\" cannot be started here; the profiles are dev"
    );
    session.reply(answer("done"));

    // The grant holds what it held: a child's is carved from it, and no
    // other conversation is without anything.
    let state = session.machine.state();
    let grant = state.grant().unwrap();
    assert!(grant.shows("slack", None) && grant.starts("ops"));
    assert!(state.has(Builtin::Mcp).unwrap().is_empty());
    assert_eq!(settings(&session).off[&Builtin::Agent].len(), 1);

    // On again, it is said once, and nothing is kept of a tool all on.
    change(&mut session, switched(Builtin::Mcp, "jira", true));
    change(&mut session, switched(Builtin::Mcp, "slack", true));
    assert!(!settings(&session).off.contains_key(&Builtin::Mcp));
    session.prompt("second");
    session.reply(answer("done"));

    let said = prompts(&session);
    assert_eq!(
        said[2..],
        [
            "[`mcp` servers from now on: none]",
            "[`mcp` servers from now on: jira, slack]",
            "second",
        ]
    );

    // And a reader of the log alone knows the same.
    let replayed = State::replay(&session.log).unwrap();
    assert_eq!(replayed.has(Builtin::Agent).unwrap(), ["dev"]);
    assert_eq!(replayed.note(), None);
    assert_eq!(replayed.glance().off, settings(&session).off);
    assert_eq!(replayed.glance().held[&Builtin::Mcp], ["jira", "slack"]);
    assert_eq!(replayed.glance().held[&Builtin::Agent], ["dev", "ops"]);
}

#[test]
fn toggling_effort_preserves_measurement_writes_no_frame_and_keeps_default_effort() {
    use lh_core::{
        model::ModelResult,
        usage::{Speed, Usage},
    };
    use lh_session::machine::Exchange;

    let mut cfg = auto();
    cfg.default_effort = Some(Effort::Low);
    let mut session = Session::new(cfg.clone());

    session.prompt("hello");
    let (id, request) = session.request_body();
    assert_eq!(request.effort, Some(Effort::Low));

    let metered = Usage {
        prompt_tokens: 120,
        completion_tokens: 15,
        cached_tokens: None,
        cache_write_tokens: None,
        cache_write_1h_tokens: None,
        reasoning_tokens: None,
        cost_usd: None,
    };
    let mut exchange = Exchange {
        result: Ok(ModelResult {
            message: Assistant::text("hi".into()),
            usage: None,
            speed: Speed::default(),
            replaced: Vec::new(),
        }),
        usage: Some(metered),
        cost_usd_estimate: Some(0.05),
        ..answer("hi")
    };
    exchange.sent.body_sha256 = "0123456789abcdef".into();
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(exchange),
    });

    let measured_before = session.machine.state().glance().measured;
    let measured_ms_before = session.machine.state().glance().measured_ms;
    let measured_len_before = session.machine.state().measured_len();
    assert_eq!(measured_before.unwrap().prompt_tokens, 120);
    assert!(measured_ms_before > Wall::from_millis(0));
    assert_eq!(measured_len_before, 2);

    let log_before = session.log.len();
    change(&mut session, effort(Some(Effort::High)));

    assert_eq!(session.log.len(), log_before + 1);
    assert!(matches!(session.log.last(), Some(Record::Settings(_))));
    assert_eq!(session.machine.state().glance().effort, Some(Effort::High));
    assert_eq!(session.machine.state().glance().measured, measured_before);
    assert_eq!(
        session.machine.state().glance().measured_ms,
        measured_ms_before
    );
    assert_eq!(session.machine.state().measured_len(), measured_len_before);

    // Replaying preserves the chosen effort on the next request.
    let mut resumed = Session::resumed(cfg, session.log);
    resumed.prompt("again");
    let (_, request) = resumed.request_body();
    assert_eq!(request.effort, Some(Effort::High));
}

#[test]
fn clearing_effort_does_not_resurrect_profile_default_and_rename_preserves_it() {
    let mut cfg = auto();
    cfg.default_effort = Some(Effort::Low);
    let mut session = Session::new(cfg);

    // Renaming before any Settings record exists preserves the profile default effort.
    change(&mut session, named("renamed"));
    assert_eq!(settings(&session).effort, Some(Effort::Low));
    assert_eq!(session.machine.state().glance().effort, Some(Effort::Low));

    session.prompt("first");
    let (id, request) = session.request_body();
    assert_eq!(request.effort, Some(Effort::Low));
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(answer("done")),
    });

    // Clearing effort to None stays None on Glance and subsequent requests.
    change(&mut session, effort(None));
    assert_eq!(settings(&session).effort, None);
    assert_eq!(session.machine.state().glance().effort, None);

    session.prompt("second");
    let (_, request) = session.request_body();
    assert_eq!(request.effort, None);
}

#[test]
fn profile_switch_inherits_new_default_effort_unless_explicitly_overridden() {
    let mut session = Session::new(auto());
    let mut frame = session.machine.state().frame().unwrap().clone();
    frame.model = "other-model".into();

    let mut other_cfg = config(serde_json::json!({}));
    other_cfg.grant.own.profile = "other".into();
    other_cfg.default_effort = Some(Effort::Medium);

    change(
        &mut session,
        SettingsChange {
            profile: Some("other".into()),
            effort: Some(other_cfg.default_effort),
            frame: Some(frame.clone()),
            config: Some(other_cfg.clone()),
            ..SettingsChange::default()
        },
    );
    assert_eq!(settings(&session).effort, Some(Effort::Medium));
    assert_eq!(
        session.machine.state().glance().effort,
        Some(Effort::Medium)
    );

    session.prompt("inherited");
    let (id, request) = session.request_body();
    assert_eq!(request.effort, Some(Effort::Medium));
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(answer("done")),
    });

    // Switching with an explicit effort override keeps the override instead of the default.
    let mut third_cfg = other_cfg;
    third_cfg.grant.own.profile = "third".into();
    third_cfg.default_effort = Some(Effort::Low);

    change(
        &mut session,
        SettingsChange {
            profile: Some("third".into()),
            effort: Some(Some(Effort::High)),
            frame: Some(frame),
            config: Some(third_cfg),
            ..SettingsChange::default()
        },
    );
    assert_eq!(settings(&session).effort, Some(Effort::High));
    assert_eq!(session.machine.state().glance().effort, Some(Effort::High));

    session.prompt("overridden");
    let (_, request) = session.request_body();
    assert_eq!(request.effort, Some(Effort::High));
}

/// `grant` carved out of a parent that starts its profile and `other`.
fn under(grant: &lh_core::grant::Grant, other: &str) -> lh_core::grant::Grant {
    let own = grant.own.clone();
    let parent = lh_core::grant::Layer {
        profile: "parent".into(),
        agents: [own.profile.clone(), other.into()].into(),
        ..Default::default()
    };

    lh_core::grant::Grant::root(grant.tree, parent)
        .carve(own)
        .unwrap()
}

#[test]
fn agent_profile_descriptions_are_advertised_in_notes_and_follow_switches() {
    let mut cfg = auto();
    cfg.grant.own.agents = ["cheap".into(), "strong".into()].into();
    let mut session = Session::new(cfg);

    change(
        &mut session,
        SettingsChange {
            agent_descriptions: Some(
                [("cheap".into(), "Fast triage".into())]
                    .into_iter()
                    .collect(),
            ),
            ..SettingsChange::default()
        },
    );

    let note = session.machine.state().note().unwrap();
    assert!(
        note.contains("[`agent` profiles: cheap (Fast triage), strong]"),
        "{note}"
    );

    session.prompt("go");
    session.reply(answer("done"));

    change(&mut session, switched(Builtin::Agent, "cheap", false));
    let note = session.machine.state().note().unwrap();
    assert_eq!(note, "[`agent` profiles from now on: strong]");

    session.prompt("next");
    session.reply(answer("done"));

    // Turning `cheap` back on restores its description.
    change(&mut session, switched(Builtin::Agent, "cheap", true));
    let note = session.machine.state().note().unwrap();
    assert_eq!(
        note,
        "[`agent` profiles from now on: cheap (Fast triage), strong]"
    );

    session.prompt("updated");
    session.reply(answer("done"));

    // Updating descriptions mid-session emits a change note.
    change(
        &mut session,
        SettingsChange {
            agent_descriptions: Some(
                [
                    ("cheap".into(), "Fast triage".into()),
                    ("strong".into(), "Deep reasoning".into()),
                ]
                .into_iter()
                .collect(),
            ),
            ..SettingsChange::default()
        },
    );
    let note = session.machine.state().note().unwrap();
    assert_eq!(
        note,
        "[`agent` profiles from now on: cheap (Fast triage), strong (Deep reasoning)]"
    );

    // A carved child speaks of the profiles its own layer names, and of no
    // other: the layer of the parent it was carved from adds none.
    let mut carved = auto();
    carved.grant.own.agents = ["cheap".into()].into();
    carved.grant = under(&carved.grant, "strong");
    let mut child = Session::new(carved);
    change(
        &mut child,
        SettingsChange {
            agent_descriptions: Some(
                [
                    ("cheap".into(), "Mine".into()),
                    ("strong".into(), "Theirs".into()),
                ]
                .into_iter()
                .collect(),
            ),
            ..SettingsChange::default()
        },
    );
    let note = child.machine.state().note().unwrap();
    assert!(note.contains("[`agent` profiles: cheap (Mine)]"), "{note}");
    assert!(!note.contains("Theirs"), "{note}");

    // And the same the other way around: it is the own layer's names that
    // are spoken of, whichever names the layer above it has.
    let mut swapped = auto();
    swapped.grant.own.agents = ["strong".into()].into();
    swapped.grant = under(&swapped.grant, "cheap");
    let mut child = Session::new(swapped);
    change(
        &mut child,
        SettingsChange {
            agent_descriptions: Some(
                [
                    ("cheap".into(), "Mine".into()),
                    ("strong".into(), "Theirs".into()),
                ]
                .into_iter()
                .collect(),
            ),
            ..SettingsChange::default()
        },
    );
    let note = child.machine.state().note().unwrap();
    assert!(
        note.contains("[`agent` profiles: strong (Theirs)]"),
        "{note}"
    );
    assert!(!note.contains("Mine"), "{note}");
}

#[test]
fn a_parents_grant_prunes_no_switch_mid_turn_and_the_childs_own_does() {
    use lh_core::{
        grant::Grant,
        record::{Dispatch, InputOrigin},
    };

    let mut cfg = auto();
    let own = &mut cfg.grant.own;
    own.agents.insert("helper".into());
    own.agents.insert("extra".into());

    let mut session = Session::new(cfg);
    session.prompt("busy");

    // Stage two switches while busy: both are held for the next step.
    change(&mut session, switched(Builtin::Agent, "helper", false));
    change(&mut session, switched(Builtin::Agent, "extra", false));
    assert_eq!(session.machine.runtime().pending.switches.len(), 2);

    // A parent sends a prompt carrying a grant that only holds `helper`: its
    // profile is the parent's, so both switches the child staged stay.
    let mut parent_grant = Grant::default();
    parent_grant.own.profile = "parent".into();
    parent_grant.own.agents.insert("default".into());
    parent_grant.own.agents.insert("helper".into());

    session.feed(Input::Prompt {
        attended: false,
        client: "0000000000000000".into(),
        key: 1,
        text: "narrowed follow-up".into(),
        own: None,
        files: Vec::new(),
        origin: InputOrigin::Parent {
            dispatch: Dispatch {
                turn: 1,
                tool_call_id: "c0".into(),
                parent_bytes: 1,
            },
        },
        grant: Some(Box::new(parent_grant)),
    });

    assert_eq!(
        session.machine.runtime().pending.switches.len(),
        2,
        "the parent's profile is not the child's"
    );
    assert!(session.machine.fault().is_none());

    // The child's own profile drops `extra`: that switch is pruned, and
    // `helper` stays.
    let mut narrowed = auto();
    narrowed.grant.own.agents.insert("helper".into());
    change(
        &mut session,
        SettingsChange {
            config: Some(narrowed),
            ..SettingsChange::default()
        },
    );

    let pending_switches = &session.machine.runtime().pending.switches;
    assert_eq!(pending_switches.len(), 1);
    assert_eq!(pending_switches[0].name, "helper");
    assert!(session.machine.fault().is_none());

    // Completing the active reply settles pending settings without faulting.
    session.reply(answer("first"));
    assert!(session.machine.fault().is_none());
    assert!(!session.machine.settings_pending());
    assert!(
        session
            .machine
            .state()
            .has(Builtin::Mcp)
            .unwrap()
            .is_empty()
    );

    // Finish the follow-up reply cleanly.
    session.reply(answer("second"));
    assert!(session.machine.is_idle());
    assert!(session.machine.fault().is_none());
}

#[test]
fn runtime_efforts_reflect_staged_profile_switch_mid_turn() {
    let mut cfg = auto();
    cfg.efforts = Some(vec![Effort::Low, Effort::Medium, Effort::High]);
    let mut session = Session::new(cfg);
    session.prompt("start");

    assert_eq!(
        session.machine.runtime().efforts,
        Some(vec![Effort::Low, Effort::Medium, Effort::High])
    );

    // Narrowing staged profile exposes only the staged profile's efforts.
    let mut narrow_cfg = auto();
    narrow_cfg.grant.own.profile = "narrow".into();
    narrow_cfg.efforts = Some(vec![Effort::Low, Effort::High]);
    let mut narrow_frame = session.machine.state().frame().unwrap().clone();
    narrow_frame.wire = Wire::AnthropicMessages;
    change(
        &mut session,
        SettingsChange {
            profile: Some("narrow".into()),
            frame: Some(narrow_frame),
            config: Some(narrow_cfg),
            ..SettingsChange::default()
        },
    );
    assert_eq!(
        session.machine.runtime().efforts,
        Some(vec![Effort::Low, Effort::High])
    );

    // Staged profile without explicit efforts falls back to the staged frame's wire efforts.
    let mut wire_cfg = auto();
    wire_cfg.grant.own.profile = "wire-default".into();
    wire_cfg.efforts = None;
    let mut wire_frame = session.machine.state().frame().unwrap().clone();
    wire_frame.wire = Wire::OpenaiResponses;
    change(
        &mut session,
        SettingsChange {
            profile: Some("wire-default".into()),
            frame: Some(wire_frame),
            config: Some(wire_cfg),
            ..SettingsChange::default()
        },
    );
    assert_eq!(
        session.machine.runtime().efforts,
        Some(Wire::OpenaiResponses.efforts().to_vec())
    );
}

#[test]
fn runtime_defers_settings_matches_machine_deferral_across_stages() {
    let mut cfg = auto();
    cfg.compact_prompt = Some("Summarize.".into());
    let mut session = Session::new(cfg);
    assert!(!session.machine.runtime().defers_settings);

    // Active reply request defers settings and compaction.
    session.prompt("work");
    assert!(session.machine.runtime().defers_settings);

    // Reply backoff applies settings/compaction immediately.
    session.reply(failed("HttpStatus", 503));
    assert!(session.machine.deadline().is_some());
    assert!(!session.machine.runtime().defers_settings);

    // Triggering manual compaction during reply backoff starts a summary request,
    // which defers settings both while active and during summary backoff.
    session.feed(Input::Compact { focus: None });
    assert!(session.machine.runtime().defers_settings);
    session.reply(failed("HttpStatus", 503));
    assert!(session.machine.deadline().is_some());
    assert!(session.machine.runtime().defers_settings);
}

/// The shells a target moves are the profile's the session would run now, a
/// switch of profile included.
#[test]
fn the_runtime_names_the_shells_a_target_moves_as_the_profile_now_is() {
    use lh_session::machine::ShellLimits;

    let mut session = Session::new(auto());
    assert_eq!(
        session.machine.runtime().moving_shells,
        Some(Vec::<String>::new())
    );

    let mut profile = auto();
    profile.shells = vec![
        ShellLimits {
            name: "shell".into(),
            moves: true,
            ..ShellLimits::default()
        },
        ShellLimits {
            name: "box".into(),
            ..ShellLimits::default()
        },
    ];

    // Staged under a turn in flight: the shells the next request runs.
    session.prompt("hello");
    let _ = session.request();
    let frame = session.machine.state().frame().unwrap().clone();
    change(
        &mut session,
        SettingsChange {
            profile: Some("default".into()),
            frame: Some(frame),
            config: Some(profile),
            ..SettingsChange::default()
        },
    );
    assert_eq!(
        session.machine.runtime().moving_shells,
        Some(vec!["shell".to_owned()])
    );
}

/// The one place that says which model a session runs on once what it took
/// is in force: the host reads a profile or a changed file for that model,
/// and keeps no copy of its own.
#[test]
fn the_model_a_session_took_is_the_one_in_force_or_the_one_waiting() {
    let on = |session: &Session, model: &str| {
        let mut frame = session.machine.state().frame().unwrap().clone();
        frame.model = format!("{model}-id");

        SettingsChange {
            model: Some(model.into()),
            frame: Some(frame),
            config: Some(auto()),
            ..SettingsChange::default()
        }
    };

    // None chosen is the profile's own.
    let mut session = Session::new(auto());
    assert_eq!(session.machine.model(), None);

    // Taken while idle, it is in force.
    let fast = on(&session, "fast");
    change(&mut session, fast);
    assert!(!session.machine.settings_pending());
    assert_eq!(session.machine.model(), Some("fast"));

    // Taken while a request is out, it waits, and is the one already.
    session.prompt("busy");
    let deep = on(&session, "deep");
    change(&mut session, deep);
    assert!(session.machine.settings_pending());
    assert_eq!(settings(&session).model.as_deref(), Some("fast"));
    assert_eq!(session.machine.model(), Some("deep"));

    // A change that names none leaves it, and one refused says nothing.
    change(&mut session, effort(Some(Effort::High)));
    assert_eq!(session.machine.model(), Some("deep"));
    let unread = SettingsChange {
        model: Some("nowhere".into()),
        ..SettingsChange::default()
    };
    assert!(!session.has(|effect| matches!(effect, Effect::Refused(_))));
    change(&mut session, unread);
    assert!(session.has(|effect| matches!(effect, Effect::Refused(_))));
    assert_eq!(session.machine.model(), Some("deep"));

    // The empty name is the profile's own again, waiting or in force.
    let own = on(&session, "");
    change(&mut session, own);
    assert_eq!(session.machine.model(), None);
    session.reply(answer("done"));
    assert!(session.machine.is_idle());
    assert_eq!(settings(&session).model, None);
    assert_eq!(session.machine.model(), None);
}
