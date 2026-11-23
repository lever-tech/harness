//! What a page asks of the coordinator, as one JSON object.
//!
//! An action says what the person did, never what the owner should be told:
//! the coordinator works out the line of the protocol, from the state it
//! holds and the action it is given. A page that has just loaded says
//! `connect`, and everything else follows from the list the owner sends.
use lh_core::{model::Effort, record::Switch};
use lh_session::protocol::Launch;
use serde::{Deserialize, Serialize};

/// How much of a conversation to show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ZoomMode {
    /// Cycle to the next level: story -> steps -> everything -> story.
    #[default]
    Next,
    /// Prompts and answers only.
    #[serde(alias = "summary")]
    Story,
    /// A line for each step.
    Steps,
    /// Every output, thought, and ledger.
    All,
    /// One level towards everything.
    More,
    /// One level towards the story.
    Less,
}

/// One thing a page asks for.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// The stream is up: here is who this page is. `client` is sixteen
    /// lowercase hex digits, not all zero: the name its prompts go under,
    /// for the life of the document.
    Connect {
        client: String,
        #[serde(default)]
        utc_offset_seconds: i32,
        #[serde(default)]
        wall_ms: Option<u64>,
    },
    /// The stream went. What only a connection tells is gone with it, and
    /// a prompt in flight is unresolved until something says otherwise.
    Lost,
    /// Follow this session, or nothing at all.
    Select { session: Option<String> },
    /// Which profiles a session can be of.
    Profiles,
    /// Make a session of `profile` in `directory` on the owner's machine.
    Create { profile: String, directory: String },
    /// Send `text` to `session`.
    Send { session: String, text: String },
    /// Stop the turn of `session`, if `token` is the one shown for it.
    Stop { session: String, token: String },
    /// Go on with the turn that failed or was stopped, if `token` is the one
    /// shown for it.
    Continue { session: String, token: String },
    /// Answer the waiting call of `session`, if `token` is the one shown.
    Answer {
        session: String,
        token: String,
        allow: bool,
        #[serde(default)]
        note: Option<String>,
    },
    /// Read records before the window shown.
    Earlier { session: String },
    /// Send the unresolved prompt again, under the key it already has.
    RetryPrompt,
    /// Put the kept prompt away: the person has its text.
    DismissRecovered,
    /// What is in sight now, on the page's own clock. `session` and `seq`
    /// absent, or null, mean nothing of a session's end is eligible.
    Sight {
        session: Option<String>,
        seq: Option<String>,
        /// Milliseconds of the page's monotonic clock.
        now_ms: f64,
        /// Optional wall clock milliseconds for cache-warmth display.
        #[serde(default)]
        wall_ms: Option<u64>,
    },
    /// Change the conversation zoom level.
    Zoom {
        #[serde(default)]
        mode: ZoomMode,
    },
    /// Switch to the next (or previous) session that needs attention.
    NextWaiting {
        #[serde(default)]
        back: bool,
    },
    /// Switch back to the session shown before this one.
    Before,
    /// Change the session's settings (name, effort, profile, shell, switch).
    Set {
        session: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        effort: Option<Effort>,
        #[serde(default)]
        profile: Option<String>,
        #[serde(default)]
        shell: Option<Launch>,
        #[serde(default)]
        switch: Option<Switch>,
    },
    /// Summarize the session's context now, with an optional focus.
    Compact {
        session: String,
        #[serde(default)]
        focus: Option<String>,
    },
    /// Rewind the session's context back to record `to`.
    Rewind { session: String, to: String },
    /// Fork the session beside itself.
    Fork { session: String },
    /// Put the session away out of the list.
    Archive { session: String },
    /// Delete the session and its files.
    Delete { session: String },
    /// Warm the provider's cache for the session's prefix.
    Warm { session: String },
    /// Take queued prompts back into the draft. When `inputs` is empty,
    /// withdraws the latest queued prompt.
    Withdraw {
        session: String,
        #[serde(default)]
        inputs: Vec<String>,
    },
    /// Ask the owner for the files loadable with `@MOUNT/PATH` for `profile`
    /// (or the shown session's profile when absent).
    Loadable {
        #[serde(default)]
        profile: Option<String>,
    },
    /// Ask the owner for recently written prompts across sessions.
    Recall,
}

impl Action {
    /// Whether this is something the person did, rather than what the page
    /// reports of itself: what a person does puts the last line away.
    pub fn is_intent(&self) -> bool {
        !matches!(self, Self::Sight { .. } | Self::Lost)
    }

    /// The milliseconds of a page's clock, where they are a time at all.
    pub fn moment(&self) -> Option<u64> {
        match self {
            Self::Sight { now_ms, .. } => {
                let moment = *now_ms;

                let range = 0.0..9.0e15;

                (moment.is_finite() && range.contains(&moment)).then_some(moment as u64)
            }
            _ => None,
        }
    }
}
