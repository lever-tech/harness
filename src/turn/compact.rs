//! Compaction: a turn whose prompt asks for a summary, then an edit that only
//! deletes. It keeps the system prompt, the prompt, and its summary. Between
//! turns past the soft bound, or mid-turn past the hard one, followed by the
//! resume prompt. The harness writes no text.
use super::{Event, Outcome, Turn};
use crate::{
    config::Int,
    conversation::{Message, Prompt, Role},
    error::{Error, Result},
    session::{Entry, Record},
};

impl Turn<'_, '_> {
    /// Compacts between turns once the last response reached
    /// `compact_soft_tokens`, else `compact_hard_tokens`. A failure is
    /// reported and the turn goes on.
    pub(super) fn soft_compact(&mut self) -> Result<()> {
        let profile = &self.cfg.profile;
        if !self.full(profile.compact_soft_tokens.or(profile.compact_hard_tokens)) {
            return Ok(());
        }
        match self.compact(self.compact_prompt.clone()) {
            Err(error) if error.name() == "Cancelled" => Err(error),
            _ => Ok(()),
        }
    }
    /// Compacts mid-turn, after a batch, once the last response reached
    /// `compact_hard_tokens`; then the resume prompt goes on with the turn.
    /// A failure is reported and the turn goes on.
    pub(super) fn hard_compact(&mut self) -> Result<()> {
        if self.compacting || !self.full(self.cfg.profile.compact_hard_tokens) {
            return Ok(());
        }
        match self.compact(self.compact_prompt.clone()) {
            Ok(_) => {
                let mut message = Message::text(Role::User, self.resume_prompt.clone());
                message.prompt = Some(Prompt::Resume);
                self.record(message, None)
            }
            Err(error) if error.name() == "Cancelled" => Err(error),
            Err(_) => Ok(()),
        }
    }
    /// Whether the last response's tokens reached `limit`.
    fn full(&self, limit: Option<Int<1, 1_000_000_000>>) -> bool {
        let last = self.session.history.usage.last;
        limit.zip(last).is_some_and(|(limit, last)| {
            last.prompt_tokens + last.completion_tokens >= u64::from(limit.0)
        })
    }
    /// Sends `prompt` as a user message and keeps its summary. On failure
    /// nothing changes.
    pub(super) fn compact(&mut self, prompt: String) -> Result<Outcome> {
        if !fresh(&self.session.history.messages) {
            return Err(Error::new("NothingToCompact"));
        }
        self.compacting = true;
        let result = self.summarize(prompt);
        self.compacting = false;
        result
    }
    fn summarize(&mut self, prompt: String) -> Result<Outcome> {
        let before = self.session.history.messages.len();
        let mut message = Message::text(Role::User, prompt);
        message.prompt = Some(Prompt::Compact);
        self.emit(Event::Compacting)?;
        let result = self.record(message, None).and_then(|()| self.steps());
        let result = result.and_then(|_| {
            let messages = &self.session.history.messages;
            let start = summary(messages, before + 1).ok_or(Error::new("EmptySummary"))?;
            let mut entries = vec![Entry::Keep(0), Entry::Keep(before)];
            entries.extend((start..messages.len()).map(Entry::Keep));
            let removed = messages.len() - entries.len();
            self.session.append(Record::Edit { messages: entries })?;
            Ok(removed)
        });
        let error = match result {
            Ok(removed) => {
                self.emit(Event::Compacted {
                    removed,
                    error: None,
                })?;
                return Ok(Outcome::Completed);
            }
            Err(error) => error,
        };
        // Back to the conversation before the prompt.
        let messages = (0..before).map(Entry::Keep).collect();
        if self.session.history.messages.len() > before {
            self.session.append(Record::Edit { messages })?;
        }
        self.emit(Event::Compacted {
            removed: 0,
            error: Some(error.name()),
        })?;
        Err(error)
    }
}

/// Whether a user message came after the last compaction prompt, so there is
/// something new to compact.
fn fresh(messages: &[Message]) -> bool {
    let compacted = messages
        .iter()
        .rposition(|m| m.prompt == Some(Prompt::Compact));
    let start = compacted.map_or(0, |n| n + 1);
    (messages[start..].iter()).any(|m| m.role == Role::User)
}

/// Where the summary starts: the assistant messages without calls that end
/// the conversation, from `from` on, if any of them has text.
fn summary(messages: &[Message], from: usize) -> Option<usize> {
    let reply = |m: &Message| m.role == Role::Assistant && m.tool_calls.is_empty();
    let count = (messages[from..].iter().rev())
        .take_while(|m| reply(m))
        .count();
    let start = messages.len() - count;
    (messages[start..].iter())
        .any(|m| m.content.as_deref().is_some_and(|c| !c.trim().is_empty()))
        .then_some(start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::Call;

    fn text(role: Role, content: &str) -> Message {
        Message::text(role, content.into())
    }
    fn prompt() -> Message {
        Message {
            prompt: Some(Prompt::Compact),
            ..text(Role::User, "summarize")
        }
    }

    #[test]
    fn only_a_user_message_since_the_last_compaction_needs_one() {
        let system = text(Role::System, "s");
        let summary = text(Role::Assistant, "summary");
        let resume = Message {
            prompt: Some(Prompt::Resume),
            ..text(Role::User, "go on")
        };
        assert!(!fresh(std::slice::from_ref(&system)));
        assert!(fresh(&[system.clone(), text(Role::User, "u")]));
        assert!(!fresh(&[system.clone(), prompt(), summary.clone()]));
        assert!(fresh(&[system.clone(), prompt(), summary.clone(), resume]));
        assert!(fresh(&[system, prompt(), summary, text(Role::User, "u")]));
    }

    #[test]
    fn summary_is_the_text_that_ends_the_turn() {
        let call = Message {
            tool_calls: vec![Call::shell("c1".into(), "{}".into())],
            ..text(Role::Assistant, "")
        };
        let mut messages = vec![
            text(Role::System, "s"),
            prompt(),
            call,
            text(Role::Assistant, "part"),
            text(Role::Assistant, "rest"),
        ];
        assert_eq!(summary(&messages, 2), Some(3));
        messages.push(text(Role::Assistant, " "));
        assert_eq!(summary(&messages, 2), Some(3));
        assert_eq!(summary(&messages[..3], 2), None);
        assert_eq!(summary(&[text(Role::Assistant, " ")], 0), None);
    }
}
