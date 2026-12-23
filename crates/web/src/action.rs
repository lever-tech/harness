//! What a page asks of the coordinator, as one JSON object.
//!
//! An action says what the person did, never what the owner should be told:
//! the coordinator works out the line of the protocol, from the state it
//! holds and the action it is given. A page that has just loaded says
//! `connect`, and everything else follows from the list the owner sends.
use lh_core::time::Wall;
use serde::{Deserialize, Serialize};

/// Which way the approval queue is stepped: to the one after the one shown,
/// or to the one before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewWay {
    Next,
    Prev,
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
        wall_ms: Option<Wall>,
    },
    /// The stream went. What only a connection tells is gone with it, and
    /// a prompt in flight is unresolved until something says otherwise.
    Lost,
    /// Follow this session, or nothing at all.
    Select { session: Option<String> },
    /// Which profiles a session can be of.
    Profiles,
    /// Make a session of the owner's default profile, in its home: what a
    /// session runs on is changed in the session, never asked up front.
    Create,
    /// Send `text` to `session`.
    Send { session: String, text: String },
    /// What the person has typed in `session` and not sent: it is kept by the
    /// owner, beside the session, a moment after the last edit and again when
    /// the page is left. `caret` is where they left it, in the units a text
    /// field counts, so that the draft opens where they stopped, and `from`
    /// is the revision of the draft it was written from: the owner takes a
    /// save only from the draft it holds.
    Draft {
        session: String,
        text: String,
        #[serde(default)]
        caret: usize,
        #[serde(default)]
        from: u64,
    },
    /// Ask for the number the file `name` of `session` is to be uploaded
    /// under: the page sends its bytes under it, and the owner answers
    /// `uploaded` by it.
    StartUpload { session: String, name: String },
    /// Release the in-flight upload slot `tag` when the HTTP upload failed
    /// before reaching the owner, so sending is not blocked until reconnect.
    CancelUpload { tag: u64 },
    /// Take the uploaded file `id` out of what a prompt of `session` would
    /// carry. Nothing is sent: the owner still holds the file.
    Detach {
        session: String,
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        slot: Option<u64>,
    },
    /// Stop the turn of `session`, if `token` is the one shown for it.
    Stop { session: String, token: String },
    /// Answer the waiting call of `session`, if `token` is the one shown.
    Answer {
        session: String,
        token: String,
        allow: bool,
        #[serde(default)]
        note: Option<String>,
    },
    /// Look at the approval `token` names, or at the one after it or before
    /// it in the queue beneath `session`.
    Review {
        session: String,
        token: String,
        way: ReviewWay,
    },
    /// Send the queued prompts of `session` into the turn running now.
    Steer { session: String },
    /// Go back to before the prompt `block` names, in `session`.
    Rewind { session: String, block: String },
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
        wall_ms: Option<Wall>,
        /// The person is not at the page: it is hidden, or another window
        /// has the keyboard.
        #[serde(default)]
        away: bool,
        /// What may ring now, as the page's own setting says; absent is
        /// everything.
        #[serde(default)]
        notify: Rings,
    },
    /// Run the palette's command `name`. One that needs an argument and
    /// is given none asks for it.
    Run {
        name: String,
        #[serde(default)]
        arg: Option<String>,
    },
}

/// Which needs ring at the page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Rings {
    #[default]
    All,
    /// What waits for the person: a question, and a failure.
    Needed,
    Off,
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
