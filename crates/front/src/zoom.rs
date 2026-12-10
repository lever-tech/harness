//! How much of a session shows before the person opens anything, and what
//! the zoom key cycles through. A client opens at the level its own file
//! says, and at the story where it says nothing.
use serde::Deserialize;

/// How much of a session shows before the person opens anything.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Zoom {
    /// What was asked and what was answered. Everything a turn did in
    /// between is one line.
    #[default]
    Story,
    /// And a line for each thing done: a call, a thought, a note.
    Steps,
    /// And what each of them holds: output, reasoning, the turn's ledger.
    #[serde(rename = "everything")]
    All,
}

impl Zoom {
    /// The next level, around: one key reaches all three.
    pub fn next(self) -> Self {
        match self {
            Self::Story => Self::Steps,
            Self::Steps => Self::All,
            Self::All => Self::Story,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Story => "story",
            Self::Steps => "steps",
            Self::All => "everything",
        }
    }

    /// What shows at this level, for whoever just chose it.
    pub fn about(self) -> &'static str {
        match self {
            Self::Story => "prompts and answers",
            Self::Steps => "a line for each call",
            Self::All => "every output and thought",
        }
    }
}
