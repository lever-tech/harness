//! Prompts the user sends while a turn runs. The UI writes them; the turn
//! takes them at its next pause. Bounded, so a turn that never pauses cannot
//! grow the queue without limit, and what waits still fits a prompt.
use lh_core::error::{Error, Result};
use lh_core::{
    conversation::PROMPT_LIMIT,
    text::{self, Texts},
};
use std::sync::{Mutex, MutexGuard};

/// Prompts kept at once. Together they fit one prompt, so all of them can
/// return to the prompt when a turn ends without them.
const COUNT_LIMIT: usize = 64;

#[derive(Default)]
pub struct Queue(Mutex<State>);
#[derive(Default)]
struct State {
    texts: Texts<String, COUNT_LIMIT, PROMPT_LIMIT>,
    closed: bool,
    in_flight: bool,
    defer_compaction: bool,
}
impl Queue {
    /// Keep one prompt for the turn.
    pub fn push(&self, text: &str) -> Result<()> {
        if !text::valid(text, PROMPT_LIMIT) {
            return Err(Error::new("InvalidPrompt"));
        }
        let mut queued = self.lock();
        if !queued.texts.fits(text.len()) {
            return Err(Error::new("QueueFull"));
        }
        queued.texts.push(text.into());
        Ok(())
    }
    /// Claim the oldest prompt until it is recorded or the turn ends.
    pub fn claim(&self) -> Option<String> {
        let mut queued = self.lock();
        if queued.closed || queued.in_flight {
            return None;
        }
        let text = queued.texts.get(0)?.clone();
        queued.in_flight = true;
        Some(text)
    }
    /// A prompt waits to go in: none is claimed, and the queue is not fenced.
    pub fn waiting(&self) -> bool {
        let queued = self.lock();
        !queued.closed && !queued.in_flight && queued.texts.get(0).is_some()
    }
    /// Fence all waiting input before stopping a turn. A claimed prompt is
    /// already being delivered to the next request; do not interrupt it.
    pub fn close_for_send(&self) -> bool {
        let mut queued = self.lock();
        if queued.closed || queued.in_flight || queued.texts.get(0).is_none() {
            return false;
        }
        queued.closed = true;
        true
    }
    /// Fast-track the next prompt past its pre-prompt compaction once.
    pub(crate) fn defer_compaction(&self) {
        self.lock().defer_compaction = true;
    }
    pub(crate) fn take_deferred(&self) -> bool {
        std::mem::take(&mut self.lock().defer_compaction)
    }
    /// Take the oldest prompt, once it has entered the conversation.
    pub fn pop(&self) {
        let mut queued = self.lock();
        queued.texts.pop();
        queued.in_flight = false;
    }
    /// Everything waiting, in the order it was sent.
    pub fn take(&self) -> Vec<String> {
        let mut queued = self.lock();
        queued.closed = false;
        queued.in_flight = false;
        queued.defer_compaction = false;
        queued.texts.take()
    }
    /// A lock poisoned by a panic still holds whole prompts: take them.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompts_are_taken_once_in_order() {
        let queue = Queue::default();
        assert_eq!(queue.claim(), None);
        for text in ["one", "two"] {
            queue.push(text).unwrap();
        }
        assert_eq!(queue.claim().as_deref(), Some("one"));
        queue.pop();
        assert_eq!(queue.take(), ["two"]);
        assert_eq!(queue.claim(), None);
    }

    #[test]
    fn close_and_claim_exclude_each_other_and_take_resets_both_flags() {
        let queue = Queue::default();
        assert!(!queue.close_for_send());
        for text in ["one", "two"] {
            queue.push(text).unwrap();
        }
        assert_eq!(queue.claim().as_deref(), Some("one"));
        assert_eq!(queue.claim(), None);
        assert!(!queue.close_for_send());
        queue.pop();
        assert!(queue.close_for_send());
        assert!(!queue.close_for_send());
        assert_eq!(queue.claim(), None);
        assert_eq!(queue.take(), ["two"]);
        queue.push("three").unwrap();
        assert_eq!(queue.claim().as_deref(), Some("three"));
        assert_eq!(queue.take(), ["three"]);
        queue.push("four").unwrap();
        assert!(
            queue.close_for_send(),
            "take also resets an unfinished claim"
        );
        assert_eq!(queue.take(), ["four"]);
    }

    #[test]
    fn close_racing_claim_has_exactly_one_winner_without_losing_input() {
        use std::sync::{Arc, Barrier};
        for _ in 0..32 {
            let queue = Arc::new(Queue::default());
            queue.push("one").unwrap();
            queue.push("two").unwrap();
            let ready = Arc::new(Barrier::new(2));
            let claimant = queue.clone();
            let start = ready.clone();
            let claim = std::thread::spawn(move || {
                start.wait();
                claimant.claim()
            });
            ready.wait();
            let closed = queue.close_for_send();
            let claimed = claim.join().unwrap();
            assert_ne!(closed, claimed.is_some());
            assert_eq!(queue.take(), ["one", "two"]);
            queue.push("next turn").unwrap();
            assert_eq!(queue.claim().as_deref(), Some("next turn"));
        }
    }

    #[test]
    fn compaction_deferral_is_one_shot_and_take_resets_it_even_when_empty() {
        let queue = Queue::default();
        assert!(!queue.take_deferred());
        queue.defer_compaction();
        assert!(queue.take_deferred());
        assert!(!queue.take_deferred());
        queue.defer_compaction();
        assert!(queue.take().is_empty());
        assert!(!queue.take_deferred());
        queue.push("waiting").unwrap();
        assert!(queue.close_for_send());
        queue.defer_compaction();
        assert_eq!(queue.take(), ["waiting"]);
        assert!(!queue.take_deferred());
        queue.push("next turn").unwrap();
        assert_eq!(queue.claim().as_deref(), Some("next turn"));
    }

    #[test]
    fn one_prompt_must_be_a_prompt() {
        let queue = Queue::default();
        assert_eq!(
            queue
                .push(&"x".repeat(PROMPT_LIMIT + 1))
                .err()
                .unwrap()
                .name(),
            "InvalidPrompt"
        );
        for bad in ["", "a\0b"] {
            assert_eq!(queue.push(bad).err().unwrap().name(), "InvalidPrompt");
        }
        assert_eq!(queue.claim(), None);
    }

    #[test]
    fn both_bounds_refuse_whole_and_keep_what_waited() {
        let many = Queue::default();
        for _ in 0..COUNT_LIMIT {
            many.push("y").unwrap();
        }
        assert_eq!(many.push("y").err().unwrap().name(), "QueueFull");
        assert_eq!(many.take().len(), COUNT_LIMIT);
        let heavy = Queue::default();
        heavy.push(&"y".repeat(PROMPT_LIMIT)).unwrap();
        assert_eq!(heavy.push("y").err().unwrap().name(), "QueueFull");
        assert_eq!(heavy.take().len(), 1);
    }
}
