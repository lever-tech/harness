//! What a person sees of a session and does to it, as values.
//!
//! Nothing here draws or reads a key. A surface (the terminal, a page) hands
//! in what happened and paints what comes out, so the two cannot differ in
//! what a click, a key or a fold means.
//!
//! [`outline::Outline`] is the one widget that shows a tree: the history.
//! [`page`] says what of a session goes into it. [`menu::Menu`] is the one
//! list to choose from. [`command::COMMANDS`] is everything a person can
//! do, and [`keys::Keymap`] is how keys reach it.
#![deny(unreachable_pub, clippy::pub_use)]

pub mod app;
pub mod command;
pub mod composer;
pub mod composer_paint;
pub mod keys;
pub mod menu;
pub mod outline;
pub mod page;
pub mod paint;
pub mod roster;

use lh_core::conversation::Message;
use lh_session::{protocol::WireError, record::Accepted};
use std::collections::BTreeSet;

/// A refusal a person meets in the course of work, in words; any other by
/// its bounded single-line summary.
pub fn error_words(error: &WireError) -> String {
    match error.code.as_str() {
        "SessionBusy" => "the session is at work".into(),
        "NothingToContinue" => "nothing to go on with: the last answer was finished".into(),
        "NothingToRewind" => "that is where the session is".into(),
        "NothingToWarm" => "nothing to warm: the conversation has not begun".into(),
        _ => error.summary.clone(),
    }
}

/// What `client` wrote (or explicitly asked to withdraw) of the queued prompts
/// that `inputs` withdrew, joined for draft recovery.
pub fn withdrawn_own(
    queue: &[Accepted],
    inputs: &[u64],
    client: &str,
    asked: &BTreeSet<u64>,
) -> Option<String> {
    let own = queue.iter().filter(|input| {
        (input.client == client || asked.contains(&input.id)) && inputs.contains(&input.id)
    });
    let texts: Vec<&str> = own
        .map(|input| Message::written(&input.text, input.own))
        .collect();

    (!texts.is_empty()).then(|| texts.join("\n\n"))
}

// A paint-only clock; it never changes the owner's phase or history.
mod spinner {
    pub(crate) const FRAME_MS: u64 = 125;
    const FRAMES: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];

    pub(crate) fn frame(now_ms: u64) -> &'static str {
        FRAMES[(now_ms / FRAME_MS % FRAMES.len() as u64) as usize]
    }

    pub(crate) fn due(now_ms: u64) -> Option<u64> {
        now_ms.checked_add(FRAME_MS - now_ms % FRAME_MS)
    }
}

#[cfg(test)]
mod tests {
    use super::{error_words, withdrawn_own};
    use lh_core::record::InputOrigin;
    use lh_session::{protocol::WireError, record::Accepted};
    use std::collections::BTreeSet;

    #[test]
    fn error_words_translates_known_codes_and_falls_back_to_summary() {
        assert_eq!(
            error_words(&WireError::code("SessionBusy")),
            "the session is at work"
        );
        assert_eq!(
            error_words(&WireError::code("NothingToContinue")),
            "nothing to go on with: the last answer was finished"
        );
        assert_eq!(
            error_words(&WireError::new("Other", "custom summary", None)),
            "custom summary"
        );
    }

    #[test]
    fn withdrawn_own_joins_client_and_asked_prompts() {
        let queue = vec![
            Accepted {
                id: 1,
                client: "aaaaaaaaaaaaaaaa".into(),
                key: 1,
                text: "mine\n\nattached".into(),
                own: Some(4),
                files: Vec::new(),
                at_ms: 0,
                origin: InputOrigin::View,
            },
            Accepted {
                id: 2,
                client: "bbbbbbbbbbbbbbbb".into(),
                key: 1,
                text: "other".into(),
                own: None,
                files: Vec::new(),
                at_ms: 0,
                origin: InputOrigin::View,
            },
            Accepted {
                id: 3,
                client: "bbbbbbbbbbbbbbbb".into(),
                key: 2,
                text: "asked".into(),
                own: None,
                files: Vec::new(),
                at_ms: 0,
                origin: InputOrigin::View,
            },
        ];

        let asked = BTreeSet::from([3]);
        assert_eq!(
            withdrawn_own(&queue, &[1, 2, 3], "aaaaaaaaaaaaaaaa", &asked),
            Some("mine\n\nasked".into())
        );
        assert_eq!(
            withdrawn_own(&queue, &[2], "aaaaaaaaaaaaaaaa", &BTreeSet::new()),
            None
        );
    }
}
