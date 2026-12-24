//! What a person has written in each session, and what the owner holds of it.
//!
//! The owner keeps a session's draft, so that every client of it shows the
//! same one. A save names the revision it was made from; where another client
//! wrote meanwhile the two are joined, and nothing typed is ever dropped.
use std::collections::HashMap;

/// How long after a key the draft is saved.
pub const SAVE_MS: u64 = 300;

/// How often a draft the owner refuses is asked again before the person is told.
pub const TRIES: u32 = 4;

/// The session a prompt is written for before there is one.
pub const NEW: &str = "";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Draft {
    pub text: String,
    /// In bytes of `text`, on the edge of a character.
    pub caret: usize,
    /// What the owner holds, as far as this client knows.
    saved: String,
    /// What was sent and not answered.
    sent: Option<String>,
    revision: u64,
    tries: u32,
    /// When it is to be saved, on the window's clock.
    due: Option<u64>,
    /// The prompt the last rewind put here.
    given: Option<String>,
}

/// A save to send.
#[derive(Debug, PartialEq, Eq)]
pub struct Save {
    pub text: String,
    pub caret: usize,
    pub from: u64,
}

#[derive(Default)]
pub struct Drafts(HashMap<String, Draft>);

impl Drafts {
    pub fn get(&self, session: &str) -> Draft {
        self.0.get(session).cloned().unwrap_or_default()
    }

    fn of(&mut self, session: &str) -> &mut Draft {
        self.0.entry(session.to_owned()).or_default()
    }

    /// The person wrote.
    pub fn write(&mut self, session: &str, text: &str, caret: usize, now: u64) {
        let draft = self.of(session);
        draft.caret = caret;

        if draft.text != text {
            text.clone_into(&mut draft.text);
            draft.tries = 0;
            draft.due = Some(now + SAVE_MS);
        }
    }

    /// The first moment a draft is to be saved.
    pub fn due(&self) -> Option<u64> {
        self.0
            .iter()
            .filter(|(session, _)| *session != NEW)
            .filter_map(|(_, draft)| draft.due)
            .min()
    }

    /// The saves due by `now`.
    pub fn take_due(&mut self, now: u64) -> Vec<(String, Save)> {
        let due = |draft: &Draft| draft.due.is_some_and(|due| due <= now);

        self.0
            .iter_mut()
            .filter(|(session, draft)| *session != NEW && due(draft))
            .filter_map(|(session, draft)| Some((session.clone(), draft.save()?)))
            .collect()
    }

    /// Saves everything unsaved at the next look: a connection is new, or the
    /// person is leaving.
    pub fn hurry(&mut self, afresh: bool) {
        for draft in self.0.values_mut() {
            if afresh {
                draft.sent = None;
                draft.tries = 0;
            }
            if draft.text != draft.saved {
                draft.due = Some(0);
            }
        }
    }

    /// The prompt was taken: nothing of it is a draft any more.
    pub fn sent(&mut self, session: &str) {
        let draft = self.of(session);
        draft.text.clear();
        draft.caret = 0;
        draft.due = Some(0);
    }

    /// The owner kept what this client saved.
    pub fn own(&mut self, session: &str, text: String, revision: u64, now: u64) {
        let draft = self.of(session);
        draft.saved = text;
        draft.sent = None;
        draft.tries = 0;
        draft.revision = revision;

        if draft.text != draft.saved {
            draft.due.get_or_insert(now + SAVE_MS);
        }
    }

    /// Another client wrote. `false` leaves what is written here, which has
    /// not been saved: its own save then finds the conflict.
    pub fn adopt(&mut self, session: &str, text: String, caret: usize, revision: u64) -> bool {
        let draft = self.of(session);

        if draft.text != draft.saved {
            return false;
        }
        draft.caret = caret.min(text.len());
        draft.text.clone_from(&text);
        draft.saved = text;
        draft.sent = None;
        draft.tries = 0;
        draft.revision = revision;
        draft.due = None;
        true
    }

    /// The owner holds another draft than the one saved from. `true` where
    /// both are kept, the owner's first.
    pub fn join(
        &mut self,
        session: &str,
        held: String,
        caret: usize,
        revision: u64,
        now: u64,
    ) -> bool {
        let draft = self.of(session);
        draft.sent = None;
        draft.revision = revision;
        draft.tries = 0;

        let mut both = false;

        if held.trim().is_empty() || draft.text.starts_with(&held) {
            // What is written here says all of it.
        } else if held.contains(&draft.text) {
            draft.caret = caret.min(held.len());
            draft.text.clone_from(&held);
        } else {
            draft.caret += held.len() + 2;
            draft.text = format!("{held}\n\n{}", draft.text);
            both = true;
        }

        draft.saved = held;
        draft.due = (draft.text != draft.saved).then_some(now + SAVE_MS);
        both
    }

    /// The owner did not keep a save. `false` once it was asked often enough.
    pub fn refused(&mut self, session: &str, now: u64) -> bool {
        let draft = self.of(session);
        draft.sent = None;
        draft.tries += 1;

        if draft.tries >= TRIES {
            draft.due = None;
            return false;
        }
        draft.due = Some(now + (SAVE_MS << draft.tries));
        true
    }

    /// Gives a prompt back: it is the draft where there is none, and follows
    /// what is written where there is.
    pub fn give_back(&mut self, session: &str, text: &str, now: u64) -> bool {
        let draft = self.of(session);
        let added = !draft.text.trim().is_empty();

        draft.text = match added {
            true => format!("{}\n\n{text}", draft.text),
            false => text.to_owned(),
        };
        draft.caret = draft.text.len();
        draft.due = Some(now + SAVE_MS);
        added
    }

    /// The session went back to where `text` stood, or to no prompt. The
    /// prompt an earlier rewind gave goes with the place it stood at, unless
    /// the person made it theirs; what they wrote stays, and one `recalled`
    /// is left in recall then.
    pub fn went_back(&mut self, session: &str, text: &str, recalled: bool, now: u64) {
        let draft = self.of(session);

        if draft.given.take().is_some_and(|given| given == draft.text) {
            draft.text.clear();
            draft.caret = 0;
            draft.due = Some(now + SAVE_MS);
        }
        let empty = draft.text.trim().is_empty();

        if text.is_empty() || (recalled && !empty) {
            return;
        }
        draft.given = empty.then(|| text.to_owned());
        self.give_back(session, text, now);
    }

    /// The draft written before there was a session is `session`'s.
    pub fn settle_new(&mut self, session: &str) {
        let Some(new) = self.0.remove(NEW) else {
            return;
        };
        let draft = self.of(session);
        draft.text = new.text;
        draft.caret = new.caret;
        draft.due = Some(0);
    }

    /// Forgets the sessions that are gone.
    pub fn keep(&mut self, known: &[String]) {
        self.0
            .retain(|session, _| session == NEW || known.contains(session));
    }
}

impl Draft {
    fn save(&mut self) -> Option<Save> {
        self.due = None;

        if self.text == self.saved || self.sent.as_ref() == Some(&self.text) {
            return None;
        }
        self.sent = Some(self.text.clone());

        Some(Save {
            text: self.text.clone(),
            caret: self.caret,
            from: self.revision,
        })
    }
}

/// A caret in bytes as the units the coordinator counts text in.
pub fn units(text: &str, caret: usize) -> usize {
    let mut at = caret.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    text[..at].encode_utf16().count()
}

/// The other way around.
pub fn bytes(text: &str, units: usize) -> usize {
    let mut left = units;

    for (at, each) in text.char_indices() {
        if left < each.len_utf16() {
            return at;
        }
        left -= each.len_utf16();
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(text: &str) -> Drafts {
        let mut drafts = Drafts::default();
        drafts.write("a", text, text.len(), 0);
        drafts
    }

    #[test]
    fn a_draft_is_saved_once_and_after_a_pause() {
        let mut drafts = written("one");

        assert_eq!(drafts.due(), Some(SAVE_MS));
        assert!(drafts.take_due(SAVE_MS - 1).is_empty());

        let saves = drafts.take_due(SAVE_MS);
        assert_eq!(saves[0].1.text, "one");
        assert_eq!(drafts.due(), None);

        drafts.own("a", "one".into(), 3, 400);
        drafts.write("a", "one two", 7, 500);
        assert_eq!(drafts.take_due(900)[0].1.from, 3);
    }

    #[test]
    fn what_is_written_before_there_is_a_session_is_kept_until_there_is_one() {
        let mut drafts = Drafts::default();
        drafts.write(NEW, "first", 5, 0);

        assert_eq!(drafts.due(), None);

        drafts.settle_new("a");
        assert_eq!(drafts.get(NEW), Draft::default());
        assert_eq!(drafts.take_due(0)[0].1.text, "first");
    }

    #[test]
    fn another_clients_draft_replaces_only_what_was_saved() {
        let mut drafts = written("mine");

        assert!(!drafts.adopt("a", "theirs".into(), 0, 1));
        assert_eq!(drafts.get("a").text, "mine");

        drafts.own("a", "mine".into(), 2, 0);
        assert!(drafts.adopt("a", "theirs".into(), 99, 3));
        assert_eq!(
            (drafts.get("a").text.as_str(), drafts.get("a").caret),
            ("theirs", 6)
        );
    }

    #[test]
    fn a_conflict_keeps_both() {
        let mut drafts = written("mine");

        assert!(drafts.join("a", "theirs".into(), 0, 7, 0));
        assert_eq!(drafts.get("a").text, "theirs\n\nmine");
        assert_eq!(drafts.get("a").caret, "theirs\n\nmine".len());
        assert_eq!(drafts.take_due(SAVE_MS)[0].1.from, 7);

        let mut drafts = written("mine");
        assert!(!drafts.join("a", "mine and more".into(), 2, 7, 0));
        assert_eq!(drafts.get("a").text, "mine and more");
        assert_eq!(drafts.due(), None);
    }

    #[test]
    fn a_refused_save_is_asked_a_few_times_further_apart() {
        let mut drafts = written("one");

        for tries in 1..TRIES {
            assert!(drafts.refused("a", 0));
            assert_eq!(drafts.due(), Some(SAVE_MS << tries));
        }
        assert!(!drafts.refused("a", 0));
        assert_eq!(drafts.due(), None);
    }

    #[test]
    fn a_prompt_given_back_never_replaces_what_is_written() {
        let mut drafts = written("mine");

        assert!(drafts.give_back("a", "again", 0));
        assert_eq!(drafts.get("a").text, "mine\n\nagain");
        assert!(!drafts.give_back("b", "again", 0));
        assert_eq!(drafts.get("b").text, "again");
    }

    #[test]
    fn a_rewound_prompt_goes_with_its_place_and_never_what_is_written() {
        let mut drafts = Drafts::default();

        drafts.went_back("a", "two", true, 0);
        assert_eq!(drafts.get("a").text, "two");
        drafts.went_back("a", "one", true, 0);
        assert_eq!(drafts.get("a").text, "one");
        drafts.went_back("a", "", false, 0);
        assert_eq!(drafts.get("a").text, "");

        drafts.write("a", "mine", 4, 0);
        drafts.went_back("a", "two", true, 0);
        assert_eq!(drafts.get("a").text, "mine");
        drafts.went_back("a", "", false, 0);
        assert_eq!(drafts.get("a").text, "mine");
    }

    #[test]
    fn a_caret_is_the_same_place_in_both_units() {
        let text = "é🦀x";

        for (at, _) in text.char_indices() {
            assert_eq!(bytes(text, units(text, at)), at);
        }
        assert_eq!(bytes(text, 99), text.len());
        assert_eq!(units(text, 3), 1);
    }
}
