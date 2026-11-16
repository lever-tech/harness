//! What the border of the draft says of a session, part by part.

/// One thing the border says of the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// How the history is shown, when not the usual way.
    Zoom,
    Profile,
    Model,
    /// The effort, when the person or the profile chose one.
    Effort,
    /// How many tokens the provider last counted for the context.
    Context,
    /// For how long the provider still has the context, or that it has
    /// let go and what the next request costs for it.
    Cache,
    /// What the session has cost.
    Cost,
}

impl Part {
    /// Every part by its name, in the order a file that names them all
    /// has them.
    pub const ALL: [(Self, &'static str); 7] = [
        (Self::Zoom, "zoom"),
        (Self::Profile, "profile"),
        (Self::Model, "model"),
        (Self::Effort, "effort"),
        (Self::Context, "context"),
        (Self::Cache, "cache"),
        (Self::Cost, "cost"),
    ];

    pub fn named(name: &str) -> Option<Self> {
        let found = Self::ALL.iter().find(|(_, known)| *known == name);

        found.map(|(part, _)| *part)
    }

    /// Every part, in the order of `ALL`.
    pub fn all() -> Vec<Self> {
        Self::ALL.iter().map(|(part, _)| *part).collect()
    }

    /// The parts of a file that says nothing: the profile and its effort,
    /// since the model is what the profile names.
    pub fn unsaid() -> Vec<Self> {
        vec![Self::Profile, Self::Effort]
    }
}
