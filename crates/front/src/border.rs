//! What the status bar under the draft says of a session, part by part. The
//! session's name always stands at the right end: after the right's parts
//! and the action slot, which says what the next key does. A file lists
//! what stands at the left, and what stands at the right before the action.

/// One thing the status bar says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Part {
    /// What the session is doing, or when it retries.
    Phase,
    Model,
    /// The effort, when the session offers another to run at.
    Effort,
    /// The profile the session runs as.
    Profile,
    /// How full the context is, as a share of where it compacts.
    Context,
    /// What the session and its agents have cost,
    Cost,
    /// How many agents of this session are at work.
    Agents,
    /// How many other sessions wait on the person.
    Asks,
    /// How many other sessions run.
    Running,
    /// What the plan has left.
    Plan,
    /// For how long the provider still has the context.
    Cache,
    /// How the history is shown, when not the level this client opens at.
    Zoom,
    /// A variable of one of the session's shells.
    Variable(Variable),
}

/// A variable a file writes `$NAME`, or `$SHELL.NAME` for one of the shell so
/// named: `cwd`, where the shell runs, or one of the shell's own `env`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Variable {
    /// The shell it is of: the session's first where none is named.
    pub shell: Option<String>,
    pub name: String,
}

impl Variable {
    /// Where a shell runs.
    pub const CWD: &'static str = "cwd";

    /// The variable `text` writes, where it writes one.
    pub fn read(text: &str) -> Option<Self> {
        let text = text.strip_prefix('$')?;
        let (shell, name) = match text.rsplit_once('.') {
            Some((shell, name)) => (Some(shell), name),
            None => (None, text),
        };
        let plain = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
        let named = !name.is_empty() && name.chars().all(plain);

        (named && shell != Some("")).then(|| Self {
            shell: shell.map(str::to_owned),
            name: name.to_owned(),
        })
    }
}

impl Part {
    /// Every part a word names; a variable is written `$NAME`.
    pub const ALL: [(Self, &'static str); 12] = [
        (Self::Phase, "phase"),
        (Self::Model, "model"),
        (Self::Effort, "effort"),
        (Self::Profile, "profile"),
        (Self::Context, "context"),
        (Self::Cost, "cost"),
        (Self::Agents, "agents"),
        (Self::Asks, "asks"),
        (Self::Running, "running"),
        (Self::Plan, "plan"),
        (Self::Cache, "cache"),
        (Self::Zoom, "zoom"),
    ];

    pub fn named(name: &str) -> Option<Self> {
        let found = Self::ALL.iter().find(|(_, known)| *known == name);

        match found {
            Some((part, _)) => Some(part.clone()),
            None => Variable::read(name).map(Self::Variable),
        }
    }
}

/// What each side of the status bar says, in its order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub left: Vec<Part>,
    pub right: Vec<Part>,
}

impl Default for Status {
    /// Left: phase, profile, model, effort, context, cost,
    /// agents, and where the first shell runs. Right: asks, running, plan.
    fn default() -> Self {
        use Part::*;

        Self {
            left: vec![
                Phase,
                Profile,
                Model,
                Effort,
                Context,
                Cost,
                Agents,
                Variable(self::Variable {
                    shell: None,
                    name: self::Variable::CWD.into(),
                }),
            ],
            right: vec![Asks, Running, Plan],
        }
    }
}

impl Status {
    pub fn has(&self, part: &Part) -> bool {
        self.left.contains(part) || self.right.contains(part)
    }
}
