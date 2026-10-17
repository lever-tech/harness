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
    /// it the summary is the turn's last word. A failure of the compaction
    /// itself is reported and the turn goes on; it is not retried until
    /// another response reports usage. A cancel or a failed log write stops
    /// the turn.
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
        // A compaction that failed on its own was reported and changed
        // nothing: the turn goes on.
        if self.summarize(self.cfg.prompts.compact.clone())?.is_ok() && resume {
            let mut message = Message::text(Role::User, self.cfg.prompts.resume.clone());
            message.prompt = Some(Prompt::Resume);
            self.record(message)?;
        }
        Ok(())
    }
    /// Whether the last response's tokens reached `compact_threshold`.
    fn full(&self) -> bool {
        let Some(limit) = self.cfg.profile.compact_threshold else {
            return false;
        };
        let last = self.session.history.usage.last;
        // Counts are the provider's: a sum past u64 is still full.
        let tokens =
            |last: crate::usage::Usage| last.prompt_tokens.saturating_add(last.completion_tokens);
        last.is_some_and(|last| tokens(last) >= u64::from(limit.0))
    }
    /// Sends `prompt` as a user message and keeps its summary. On failure
    /// nothing changes.
    pub(super) fn compact(&mut self, prompt: String) -> Result<()> {
        if !fresh(&self.session.history.messages) {
            return Err(Error::new("NothingToCompact"));
        }
        self.summarize(prompt)?
    }
    /// The inner error is a compaction that failed on its own: by its
    /// request, with an empty summary, or on a call that needs approval. The
    /// outer one stops the turn: a cancel, or a log that cannot be written.
    /// Either way it was reported and changed nothing.
    fn summarize(&mut self, prompt: String) -> Result<Result<()>> {
        (self.compacting, self.request_failed) = (true, false);
        let result = self.summary(prompt);
        self.compacting = false;
        result
    }
    fn summary(&mut self, prompt: String) -> Result<Result<()>> {
        let before = self.session.history.messages.len();
        let mut message = Message::text(Role::User, prompt);
        message.prompt = Some(Prompt::Compact);
        self.emit(Event::Compacting)?;
        let result = self.record(message).and_then(|()| match self.steps()? {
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
            let edit = Record::Edit { messages: entries };
            self.session.append(edit.clone())?;
            Ok((removed, edit))
        });
        let error = match result {
            Ok((removed, edit)) => {
                self.emit(Event::Record(edit))?;
                self.emit(Event::Compacted {
                    removed,
                    failure: Failure::default(),
                })?;
                return Ok(Ok(()));
            }
            Err(error) => error,
        };
        let own = !self.session.failed
            && match error.name() {
                "Cancelled" => false,
                "EmptySummary" | "ApprovalRequired" => true,
                _ => self.request_failed,
            };
        // Back to the conversation before the prompt.
        let messages = (0..before).map(Entry::Keep).collect();
        if self.session.history.messages.len() > before {
            self.log(Record::Edit { messages })?;
        }
        let result = Err(error);
        self.emit(Event::Compacted {
            removed: 0,
            failure: Failure::of(&result),
        })?;
        if own { Ok(result) } else { result.map(Ok) }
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
