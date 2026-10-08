//! Compaction: a turn whose prompt asks for a summary, then an edit that only
//! deletes. It keeps the system prompt, the prompt, and its summary. The
//! turn then sends the resume prompt, unless the compaction answered a reply
//! that ended the turn, where the summary is the last word. The harness
//! writes no text of its own.
use super::{Event, Failure, Outcome, Turn};
use crate::{
    conversation::{Message, Prompt, Role},
    error::{Error, Result},
    session::{Entry, Record},
};

impl Turn<'_, '_> {
    /// Compacts once the last response reached `compact_threshold`. `resume`
    /// sends the resume prompt so the turn goes on after the summary; without
    /// it the summary is the turn's last word. A failure is reported and the
    /// turn goes on; it is not retried until another response reports usage.
    ///
    /// Called after a batch, and once at the start of a prompt turn: a reply
    /// that ends a turn leaves no batch behind it, so the check happens one
    /// turn later, before the next user message rather than after it.
    pub(super) fn auto_compact(&mut self, resume: bool) -> Result<()> {
        // Nothing new since the last summary is nothing to compact: a no-op,
        // not the failure the explicit `:compact` reports.
        if self.compacting || !self.full() || !fresh(&self.session.history.messages) {
            return Ok(());
        }
        match self.compact(self.compact_prompt.clone()) {
            Ok(_) if resume => {
                let mut message = Message::text(Role::User, self.resume_prompt.clone());
                message.prompt = Some(Prompt::Resume);
                self.record(message, None)
            }
            Ok(_) => Ok(()),
            Err(error) if error.name() == "Cancelled" => Err(error),
            Err(_) => Ok(()),
        }
    }
    /// Whether the last response's tokens reached `compact_threshold`.
    fn full(&self) -> bool {
        let Some(limit) = self.cfg.profile.compact_threshold else {
            return false;
        };
        let last = self.session.history.usage.last;
        last.is_some_and(|last| last.prompt_tokens + last.completion_tokens >= u64::from(limit.0))
    }
    /// Sends `prompt` as a user message and keeps its summary. On failure
    /// nothing changes.
    pub(super) fn compact(&mut self, prompt: String) -> Result<()> {
        if !fresh(&self.session.history.messages) {
            return Err(Error::new("NothingToCompact"));
        }
        self.compacting = true;
        let result = self.summarize(prompt);
        self.compacting = false;
        result
    }
    fn summarize(&mut self, prompt: String) -> Result<()> {
        let before = self.session.history.messages.len();
        let mut message = Message::text(Role::User, prompt);
        message.prompt = Some(Prompt::Compact);
        self.emit(Event::Compacting)?;
        let result = self
            .record(message, None)
            .and_then(|()| match self.steps()? {
                Outcome::Completed => Ok(()),
                // A call that waits for approval leaves no summary behind it.
                Outcome::ApprovalRequired => Err(Error::new("ApprovalRequired")),
            });
        let result = result.and_then(|()| {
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
                    failure: Failure::default(),
                })?;
                return Ok(());
            }
            Err(error) => error,
        };
        // Back to the conversation before the prompt.
        let messages = (0..before).map(Entry::Keep).collect();
        if self.session.history.messages.len() > before {
            self.session.append(Record::Edit { messages })?;
        }
        let result = Err(error);
        self.emit(Event::Compacted {
            removed: 0,
            failure: Failure::of(&result),
        })?;
        result
    }
}

/// Whether the user wrote something, or a command ran, after the last
/// compaction prompt, so there is something new to compact. A prompt the
/// harness sent for itself -- a resume prompt, say -- never counts, and a
/// summary alone is nothing new.
fn fresh(messages: &[Message]) -> bool {
    let compacted = messages
        .iter()
        .rposition(|m| m.prompt == Some(Prompt::Compact));
    let start = compacted.map_or(0, |n| n + 1);
    (messages[start..].iter()).any(|m| m.typed() || m.role == Role::Tool)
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
    use crate::conversation::{Call, Status, ToolResult};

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
    fn only_new_work_since_the_last_compaction_needs_one() {
        let system = text(Role::System, "s");
        let summary = text(Role::Assistant, "summary");
        let resume = Message {
            prompt: Some(Prompt::Resume),
            ..text(Role::User, "go on")
        };
        assert!(!fresh(std::slice::from_ref(&system)));
        assert!(fresh(&[system.clone(), text(Role::User, "u")]));
        assert!(!fresh(&[system.clone(), prompt(), summary.clone()]));
        // The resume prompt is the harness's own, so it is nothing to compact.
        assert!(!fresh(&[
            system.clone(),
            prompt(),
            summary.clone(),
            resume.clone()
        ]));
        assert!(!fresh(&[
            system.clone(),
            prompt(),
            summary.clone(),
            resume,
            text(Role::Assistant, "a")
        ]));
        assert!(fresh(&[
            system.clone(),
            prompt(),
            summary.clone(),
            text(Role::User, "u")
        ]));
        // A long task that runs commands after the resume prompt can fill
        // the context again on its own.
        let result = Message::tool("c1".into(), ToolResult::new(Status::Exited), "ok".into());
        assert!(fresh(&[system, prompt(), summary, result]));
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
