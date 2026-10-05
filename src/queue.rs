//! Prompts the user sends while a turn runs. The UI writes them; the turn
//! takes them at its next pause. Bounded, so a turn that never pauses cannot
//! grow the queue without limit, and what waits still fits a prompt.
use crate::{
    error::{Error, Result},
    text,
};
use std::{
    collections::VecDeque,
    sync::{Mutex, MutexGuard},
};

/// Prompts kept at once, bytes for all of them together, and bytes of one:
/// a prompt.
const COUNT_LIMIT: usize = 64;
const BYTES_LIMIT: usize = 256 * 1024;
const PROMPT_LIMIT: usize = 256 * 1024;

#[derive(Default)]
pub struct Queue(Mutex<VecDeque<String>>);
impl Queue {
    /// Keep one prompt for the turn.
    pub fn push(&self, text: &str) -> Result<()> {
        if !text::valid(text, PROMPT_LIMIT) {
            return Err(Error::new("InvalidPrompt"));
        }
        let mut queued = self.lock();
        let bytes = queued.iter().map(String::len).sum::<usize>() + text.len();
        if queued.len() >= COUNT_LIMIT || bytes > BYTES_LIMIT {
            return Err(Error::new("QueueFull"));
        }
        queued.push_back(text.into());
        Ok(())
    }
    /// Whether a prompt waits.
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }
    /// The oldest prompt, still waiting.
    pub fn first(&self) -> Option<String> {
        self.lock().front().cloned()
    }
    /// Take the oldest prompt, once it has entered the conversation.
    pub fn pop(&self) {
        self.lock().pop_front();
    }
    /// Everything waiting, in the order it was sent.
    pub fn take(&self) -> Vec<String> {
        self.lock().drain(..).collect()
    }
    /// A lock poisoned by a panic still holds whole prompts: take them.
    fn lock(&self) -> MutexGuard<'_, VecDeque<String>> {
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
        assert!(queue.is_empty());
        for text in ["one", "two"] {
            queue.push(text).unwrap();
        }
        assert_eq!(queue.first().as_deref(), Some("one"));
        queue.pop();
        assert_eq!(queue.take(), ["two"]);
        assert!(queue.is_empty());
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
        assert!(queue.is_empty());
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
        heavy.push(&"y".repeat(BYTES_LIMIT)).unwrap();
        assert_eq!(heavy.push("y").err().unwrap().name(), "QueueFull");
        assert_eq!(heavy.take().len(), 1);
    }
}
