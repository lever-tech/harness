//! What a client tells the person who is not looking at it, and what it tells
//! the terminal it runs in.
//!
//! A ring is one event, and reaches a person; a [`Record`] is what is true
//! now, and the terminal shows it as it sees fit.

/// Why a session wants the person.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Need {
    /// It asks whether a call may run.
    Asks,
    /// It stopped on an error.
    Failed,
    /// It finished.
    Done,
}

impl Need {
    pub const ALL: &[(Self, &str)] = &[
        (Self::Asks, "asks"),
        (Self::Failed, "failed"),
        (Self::Done, "done"),
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Asks => "asks",
            Self::Failed => "failed",
            Self::Done => "done",
        }
    }
}

/// When a need rings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum When {
    /// Only while the person is not at this client.
    #[default]
    Away,
    /// Whether they are or not.
    Always,
}

/// Whose needs ring.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sessions {
    /// Every session in the list.
    #[default]
    All,
    /// The one on screen and those beneath it: one ring for each need where
    /// every session has a terminal of its own.
    Shown,
}

/// How the terminal is asked to ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    /// A desktop notification of the terminal's.
    Desktop,
    Bell,
}

/// What a client tells the terminal of itself, for one that keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Report {
    /// What the session on screen is doing: OSC 7501.
    Status,
    /// The command that brings the client back: OSC 7577.
    Resume,
}

/// What a file's `notify` says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notify {
    pub on: Vec<Need>,
    pub when: When,
    pub sessions: Sessions,
    pub how: Vec<How>,
    /// A program run for each ring, its title and its body the last two
    /// arguments. Empty is none.
    pub command: Vec<String>,
    pub report: Vec<Report>,
}

impl Default for Notify {
    fn default() -> Self {
        Self {
            on: Need::ALL.iter().map(|(need, _)| *need).collect(),
            when: When::default(),
            sessions: Sessions::default(),
            how: vec![How::Desktop, How::Bell],
            command: Vec::new(),
            report: vec![Report::Status, Report::Resume],
        }
    }
}

impl Notify {
    /// Nothing rings. What the terminal is told of the client is no ring, and
    /// is still told.
    pub fn silent() -> Self {
        Self {
            on: Vec::new(),
            ..Self::default()
        }
    }
}

/// One ring.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ring {
    /// The session it is about, where it is about one.
    pub session: Option<String>,
    pub title: String,
    pub body: String,
}

/// What a program says it is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    Working,
    /// It waits for the person to allow a call.
    Blocked,
    Error,
    Done,
}

/// What is true of one session now, as a terminal is told it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// The path beneath the session on screen, which has none itself.
    pub id: Option<String>,
    pub state: State,
    pub title: String,
    pub message: Option<String>,
}
