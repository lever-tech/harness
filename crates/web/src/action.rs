//! What a page asks of the coordinator, as one JSON object.
//!
//! An action says what the person did, never what the owner should be told:
//! the coordinator works out the line of the protocol, from the state it
//! holds and the action it is given. A page that has just loaded says
//! `connect`, and everything else follows from the list the owner sends.
use serde::Deserialize;

/// One thing a page asks for.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// The stream is up: here is who this page is. `client` is sixteen
    /// lowercase hex digits, not all zero: the name its prompts go under,
    /// for the life of the document.
    Connect {
        client: String,
        #[serde(default)]
        utc_offset_seconds: i32,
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
    },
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

/// Whether `client` is a name a page may have: sixteen lowercase hex
/// digits, not all zero, which is a parent session's.
pub fn valid_client(client: &str) -> bool {
    let digit = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
    let nonzero = client.bytes().any(|byte| byte != b'0');

    client.len() == 16 && client.bytes().all(digit) && nonzero
}
