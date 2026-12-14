//! What the status bar under the draft says of a session, part by part. The
//! session's name always stands at the right end: after the right's parts
//! and the action slot, which says what the next key does. A file lists
//! what stands at the left, and what stands at the right before the action.

/// One thing the status bar says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// What the session is doing, or when it retries.
    Phase,
    Model,
    /// The effort, when the session offers another to run at.
    Effort,
    /// The profile, when the owner lists another to choose.
    Profile,
    /// How full the context is, as a share of where it compacts.
    Context,
    /// What the session and its agents have cost, `~` where any of it is an
    /// estimate.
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
}

impl Part {
    /// Every part by its name.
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

        found.map(|(part, _)| *part)
    }
}

/// What each side of the status bar says, in its order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub left: Vec<Part>,
    pub right: Vec<Part>,
}

impl Default for Status {
    /// Left: phase, model, effort, context, cost, agents. Right: asks, running, plan.
    fn default() -> Self {
        use Part::*;

        Self {
            left: vec![Phase, Model, Effort, Context, Cost, Agents],
            right: vec![Asks, Running, Plan],
        }
    }
}

impl Status {
    pub fn has(&self, part: Part) -> bool {
        self.left.contains(&part) || self.right.contains(&part)
    }
}
