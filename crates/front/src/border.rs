//! What the border of the draft says of a session at its right, part by
//! part. The left is fixed: the session, what it and its agents have cost,
//! and the context against the model's window.

/// One thing the right of the border says of the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// How the history is shown, when not the level this client opens at.
    Zoom,
    Profile,
    Model,
    /// The effort, when the person or the profile chose one.
    Effort,
    /// For how long the provider still has the context, why the last request
    /// found none of it, or that lh's countdown has run out and what the next
    /// request costs for it.
    Cache,
}

impl Part {
    /// Every part by its name, in the order a file that names them all
    /// has them.
    pub const ALL: [(Self, &'static str); 5] = [
        (Self::Zoom, "zoom"),
        (Self::Profile, "profile"),
        (Self::Model, "model"),
        (Self::Effort, "effort"),
        (Self::Cache, "cache"),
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
