//! Whether a command can act now: the one place both surfaces ask.
//!
//! A command, picker or readout that cannot act or change is not offered.
//! What decides it is the runtime's own facts, never a client's reading of
//! them: a fact not yet stated — a session whose head has not arrived, a
//! profile list not read — leaves the command offered as it always was.
use crate::command::{Action, Command};
use lh_core::model::Effort;
use lh_session::{client::Mirror, history::Kind, protocol::Offer};
use std::collections::BTreeMap;

/// What a client knows of the session a command would act on. Every `None`
/// is a fact not yet stated, and a command it would hide is offered.
#[derive(Debug, Default)]
pub struct Facts {
    /// How many profiles the owner lists a person may choose from.
    pub profiles: Option<usize>,
    /// The efforts a session of the profile can run at, where stated.
    pub efforts: Option<Vec<Effort>>,
    /// The names of the shells the session runs now, a staged change
    /// included.
    pub shells: Option<Vec<String>>,
    /// Those of them whose record takes a target, where stated.
    pub moving: Option<Vec<String>>,
    /// What the grant holds of each tool, by its name.
    pub held: Option<BTreeMap<String, Vec<String>>>,
    /// Prompts no turn has taken yet.
    pub queue: Option<usize>,
    /// Whether the owner would take a turn to go on with.
    pub can_continue: Option<bool>,
    /// Whether the owner would take a compaction now.
    pub can_compact: Option<bool>,
    /// Whether the owner would take a warm now.
    pub can_warm: Option<bool>,
    /// Whether a turn or call of the session's runs now.
    pub running: Option<bool>,
    /// Whether a call waits for the person.
    pub asking: Option<bool>,
    /// Whether the history holds a prompt to go back before.
    pub prompts: Option<bool>,
    /// Whether the conversation holds anything to edit.
    pub conversation: Option<bool>,
    /// Whether another session was shown before this one, and is still
    /// listed.
    pub previous: Option<bool>,
    /// How many files of the profile's mounts can be sent along, where they
    /// were read.
    pub loadable: Option<usize>,
}

impl Facts {
    /// The facts a session states of itself, where its head has arrived: it
    /// states nothing of a session whose log this client has not read yet.
    pub fn of(mirror: &Mirror, profiles: Option<usize>) -> Self {
        if mirror.head().is_none() {
            return Self {
                profiles,
                ..Self::default()
            };
        }

        let glance = &mirror.glance;
        let runtime = &mirror.runtime;
        let shells = crate::effective_shells(mirror);
        let shells: Vec<String> = (shells.iter()).map(|shell| shell.name.clone()).collect();
        let asking = mirror.unanswered().is_some()
            || mirror
                .status
                .as_ref()
                .is_some_and(|status| status.phase == lh_core::status::Phase::Approval);

        Self {
            profiles,
            efforts: runtime.efforts.clone(),
            shells: Some(shells),
            moving: Some(runtime.moving_shells.clone()),
            held: Some(glance.held.clone()),
            queue: Some(glance.queue.len()),
            can_continue: Some(runtime.can_continue),
            can_compact: Some(runtime.can_compact),
            can_warm: Some(runtime.can_warm),
            running: Some(mirror.status.is_some()),
            asking: Some(asking),
            prompts: Some(!crate::prompts(mirror.history().nodes()).is_empty()),
            // A conversation is one a turn has written: a log with a header
            // and a frame and no turn has nothing to edit.
            conversation: Some(
                mirror
                    .history()
                    .nodes()
                    .iter()
                    .any(|node| matches!(node.kind, Kind::Turn(_))),
            ),
            previous: None,
            loadable: None,
        }
    }

    /// The facts a profile states before a session of it exists: what it
    /// offers a person to choose, and nothing of a session that is not
    /// there yet.
    pub fn offer(offer: &Offer, profiles: Option<usize>) -> Self {
        Self {
            profiles,
            efforts: offer.efforts.clone(),
            shells: Some(offer.shells.clone()),
            moving: Some(offer.moving_shells.clone()),
            ..Self::default()
        }
    }

    /// The facts of the session the next send makes, where no session is
    /// shown: the profile it would be of, where that profile is read.
    pub fn none() -> Self {
        Self::default()
    }

    /// Whether `command` can act now, on these facts.
    pub fn acts(&self, command: &Command) -> bool {
        match command.action {
            // One profile is no choice: the row is the value in force, and
            // reading it again is what a person does where there are others.
            Action::Profile => self.profiles.is_none_or(|profiles| profiles > 1),
            // One effort is no choice either: the row would list what the
            // session already runs at.
            Action::Effort => self
                .efforts
                .as_ref()
                .is_none_or(|efforts| efforts.len() > 1),
            // A shell whose record takes no target runs where it says: there
            // is nothing about it to change.
            Action::Shell => self.shell_moves(),
            // Nothing held of a tool is nothing to turn off or on.
            Action::Switch(tool) => self
                .held
                .as_ref()
                .is_none_or(|held| held.get(tool).is_some_and(|names| !names.is_empty())),
            Action::Withdraw => self.queue.is_none_or(|queue| queue > 0),
            Action::Continue => self.can_continue.unwrap_or(true),
            Action::Compact => self.can_compact.unwrap_or(true),
            Action::Warm => self.can_warm.unwrap_or(true),
            Action::Rewind => self.prompts.unwrap_or(true),
            // A turn that does not run has nothing to stop.
            Action::Stop => self.running.unwrap_or(true),
            // A request nobody is asked about has nothing to read whole.
            Action::Review => self.asking.unwrap_or(true),
            // A conversation that has not begun has nothing to edit.
            Action::EditContext => self.conversation.unwrap_or(true),
            Action::Before => self.previous.unwrap_or(true),
            Action::Load => self.loadable.is_none_or(|files| files > 0),

            _ => true,
        }
    }

    /// Whether naming a where changes where any of the session's shells run.
    fn shell_moves(&self) -> bool {
        let (Some(shells), Some(moving)) = (&self.shells, &self.moving) else {
            return true;
        };

        shells.iter().any(|shell| moving.contains(shell))
    }
}

/// Whether `command` can act, on the facts a client holds.
pub fn acts(command: &Command, facts: &Facts) -> bool {
    facts.acts(command)
}

#[cfg(test)]
mod tests {
    use super::{Facts, acts};
    use crate::command::{Action, COMMANDS, Command};
    use lh_core::model::Effort;
    use std::collections::BTreeMap;

    /// The command the table names `action` with.
    fn command(action: Action) -> &'static Command {
        let found = COMMANDS.iter().find(|command| command.action == action);

        found.expect("every action has a command")
    }

    /// The facts of a session that has said everything and can do nothing
    /// more: one profile, one effort, one shell that moves, nothing held,
    /// nothing queued, no turn, no call, no prompt, no conversation.
    fn quiet() -> Facts {
        Facts {
            profiles: Some(1),
            efforts: Some(vec![Effort::High]),
            shells: Some(vec!["shell".into()]),
            moving: Some(vec!["shell".into()]),
            held: Some(BTreeMap::new()),
            queue: Some(0),
            can_continue: Some(false),
            can_compact: Some(false),
            can_warm: Some(false),
            running: Some(false),
            asking: Some(false),
            prompts: Some(false),
            conversation: Some(false),
            previous: Some(false),
            loadable: Some(0),
        }
    }

    #[test]
    fn profile_acts_only_with_another_listed() {
        let mut facts = quiet();
        assert!(!acts(command(Action::Profile), &facts));

        facts.profiles = Some(2);
        assert!(acts(command(Action::Profile), &facts));

        facts.profiles = None;
        assert!(acts(command(Action::Profile), &facts), "unknown acts");
    }

    #[test]
    fn effort_acts_only_with_another_offered() {
        let mut facts = quiet();
        assert!(!acts(command(Action::Effort), &facts));

        facts.efforts = None;
        assert!(acts(command(Action::Effort), &facts), "unknown acts");

        facts.efforts = Some(vec![Effort::Low, Effort::High]);
        assert!(acts(command(Action::Effort), &facts));
    }

    #[test]
    fn shell_acts_only_where_one_moves() {
        let mut facts = quiet();
        assert!(acts(command(Action::Shell), &facts));

        facts.moving = Some(Vec::new());
        assert!(!acts(command(Action::Shell), &facts), "no shell moves");

        facts.shells = Some(Vec::new());
        facts.moving = Some(Vec::new());
        assert!(!acts(command(Action::Shell), &facts), "no shell at all");

        facts.shells = Some(vec!["box".into(), "sh".into()]);
        facts.moving = Some(vec!["sh".into()]);
        assert!(acts(command(Action::Shell), &facts), "one of two moves");
    }

    #[test]
    fn a_tool_acts_only_where_something_is_held() {
        let mut facts = quiet();
        let mcp = command(Action::Switch("mcp"));
        let agent = command(Action::Switch("agent"));
        assert!(!acts(mcp, &facts));
        assert!(!acts(agent, &facts));

        let mut held = BTreeMap::new();
        held.insert("agent".to_owned(), vec!["review".to_owned()]);
        facts.held = Some(held);
        assert!(acts(agent, &facts));
        assert!(!acts(mcp, &facts), "the other tool holds nothing");
    }

    #[test]
    fn withdraw_acts_only_with_a_queued_prompt() {
        let mut facts = quiet();
        assert!(!acts(command(Action::Withdraw), &facts));

        facts.queue = Some(1);
        assert!(acts(command(Action::Withdraw), &facts));
    }

    #[test]
    fn continue_compact_warm_and_stop_follow_the_runtime() {
        let mut facts = quiet();
        for action in [
            Action::Continue,
            Action::Compact,
            Action::Warm,
            Action::Stop,
        ] {
            assert!(
                !acts(command(action), &facts),
                "{action:?} on a quiet session"
            );
        }

        facts.can_continue = Some(true);
        facts.can_compact = Some(true);
        facts.can_warm = Some(true);
        facts.running = Some(true);
        for action in [
            Action::Continue,
            Action::Compact,
            Action::Warm,
            Action::Stop,
        ] {
            assert!(acts(command(action), &facts), "{action:?} where it acts");
        }
    }

    #[test]
    fn rewind_needs_a_prompt_and_context_a_conversation() {
        let mut facts = quiet();
        assert!(!acts(command(Action::Rewind), &facts));
        assert!(!acts(command(Action::EditContext), &facts));

        facts.prompts = Some(true);
        facts.conversation = Some(true);
        assert!(acts(command(Action::Rewind), &facts));
        assert!(acts(command(Action::EditContext), &facts));
    }

    #[test]
    fn review_needs_a_waiting_call() {
        let mut facts = quiet();
        assert!(!acts(command(Action::Review), &facts));

        facts.asking = Some(true);
        assert!(acts(command(Action::Review), &facts));
    }

    #[test]
    fn before_needs_a_previous_session_and_load_a_file() {
        let mut facts = quiet();
        assert!(!acts(command(Action::Before), &facts));
        assert!(!acts(command(Action::Load), &facts));

        facts.previous = Some(true);
        facts.loadable = Some(2);
        assert!(acts(command(Action::Before), &facts));
        assert!(acts(command(Action::Load), &facts));
    }

    #[test]
    fn unknown_facts_offer_every_command() {
        let facts = Facts::default();

        for command in COMMANDS {
            assert!(
                acts(command, &facts),
                "{} while nothing is known",
                command.name
            );
        }
    }

    #[test]
    fn a_command_no_fact_speaks_of_always_acts() {
        let facts = quiet();

        for command in COMMANDS {
            let known = matches!(
                command.action,
                Action::Profile
                    | Action::Effort
                    | Action::Shell
                    | Action::Switch(_)
                    | Action::Withdraw
                    | Action::Continue
                    | Action::Compact
                    | Action::Warm
                    | Action::Rewind
                    | Action::Stop
                    | Action::Review
                    | Action::EditContext
                    | Action::Before
                    | Action::Load
            );

            if !known {
                assert!(acts(command, &facts), "{}", command.name);
            }
        }
    }
}
