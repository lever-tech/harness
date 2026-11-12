//! Compaction: one summary response without tool execution, then an edit
//! that only deletes. It keeps the system prompt, the compaction prompt and
//! the summary. Automatic mid-run compaction sends the resume prompt; an
//! explicit one stops unless the user submitted more work.
use crate::{Engine, Run, host::Host, model::log};
use lh_core::{
    conversation::{Message, Prompt, Role},
    error::{Error, Result},
    event::Event,
    history::History,
    record::{Entry, Failure, Record},
};

impl Engine {
    /// Compacts once the last response reached `compact_threshold`. `resume`
    /// sends the resume prompt so the run goes on after the summary; without
    /// it the summary is the run's last word. A failed compaction is reported,
    /// not retried in this run, and the run goes on. A cancel or a failed log
    /// write stops the run.
    ///
    /// Called after a batch, and once at the start of a prompt run: a reply
    /// that ends a run leaves no batch behind it, so the check happens one
    /// run later, before the next user message rather than after it.
    pub fn auto_compact(&self, host: &mut dyn Host, run: &mut Run, resume: bool) -> Result<()> {
        // Nothing new since the last summary is nothing to compact: a no-op,
        // not the failure the explicit `/compact` reports.
        let history = host.history();
        if run.compaction_failed || !self.full(history) || !fresh(&history.messages) {
            return Ok(());
        }
        // A compaction that failed on its own was reported and changed
        // nothing: the run goes on.
        let prompt = self.settings.prompts.compact.clone();
        let summarized = self.summarize(host, run, prompt)?.is_ok();
        run.compaction_failed = !summarized;
        if summarized && resume {
            let mut message = Message::text(Role::User, self.settings.prompts.resume.clone());
            message.prompt = Some(Prompt::Resume);
            log(
                host,
                Record::Message {
                    input: None,
                    message,
                },
            )?;
        }
        Ok(())
    }
    /// Sends `prompt` as a user message and keeps its summary. On failure
    /// the active conversation is restored; request accounting stays logged.
    pub fn compact(&self, host: &mut dyn Host, run: &mut Run, prompt: String) -> Result<()> {
        if !fresh(&host.history().messages) {
            return Err(Error::new("NothingToCompact"));
        }
        self.summarize(host, run, prompt)?
    }
    /// Whether the last response's tokens reached `compact_threshold`.
    fn full(&self, history: &History) -> bool {
        let Some(limit) = self.settings.profile.compact_threshold else {
            return false;
        };
        // Counts are the provider's: a sum past u64 is still full.
        (history.usage.last).is_some_and(|last| {
            last.prompt_tokens.saturating_add(last.completion_tokens) >= u64::from(limit.0)
        })
    }
    /// The inner error is a compaction that failed on its own: by its
    /// request, with an empty summary, or a reply that asks to run tools. The
    /// outer one stops the run: a cancellation, or failure to write or report
    /// the history. The active conversation is restored when the log remains
    /// writable.
    fn summarize(&self, host: &mut dyn Host, run: &mut Run, prompt: String) -> Result<Result<()>> {
        run.request_failed = false;
        let before = host.history().messages.len();
        let mut message = Message::text(Role::User, prompt);
        message.prompt = Some(Prompt::Compact);
        host.observe(Event::Compacting)?;
        let result = log(
            host,
            Record::Message {
                input: None,
                message,
            },
        )
        .and_then(|()| {
            let response = self.call(host, run)?;
            // Keep the request frame and declared tools unchanged, but never
            // execute summary calls or record them as possibly performed.
            if !response.message.tool_calls.is_empty() {
                return Err(Error::new("SummaryToolCall"));
            }
            log(
                host,
                Record::Message {
                    input: None,
                    message: response.message,
                },
            )
        });
        let result = result.and_then(|()| {
            let messages = &host.history().messages;
            let start = summary(messages, before + 1).ok_or(Error::new("EmptySummary"))?;
            let mut entries = vec![
                Entry::Keep(host.history().sources[0]),
                Entry::Keep(host.history().sources[before]),
            ];
            entries.extend(
                host.history().sources[start..messages.len()]
                    .iter()
                    .copied()
                    .map(Entry::Keep),
            );
            let removed = messages.len() - entries.len();
            let edit = Record::Edit {
                kind: lh_core::record::EditKind::Compaction,
                frame: None,
                messages: entries,
            };
            // Written here, reported below: a report that fails stops the
            // run, but must not roll back an edit already in the log.
            host.append(edit.clone())?;
            Ok((removed, edit))
        });
        let mut error = match result {
            Ok((removed, edit)) => {
                host.observe(Event::Record(edit))?;
                host.observe(Event::Compacted {
                    removed,
                    failure: Failure::default(),
                })?;
                return Ok(Ok(()));
            }
            Err(error) => error,
        };
        let mut own = !host.failed()
            && match error.name() {
                Error::CANCELLED => false,
                "EmptySummary" | "SummaryToolCall" => true,
                _ => run.request_failed,
            };
        // A failed write admits no rollback: preserve its original error.
        // Otherwise restore the conversation before the prompt. A restore
        // failure is fatal too, but still ends the compaction activity.
        if !host.failed() && host.history().messages.len() > before {
            let messages = host.history().sources[..before]
                .iter()
                .copied()
                .map(Entry::Keep)
                .collect();
            if let Err(restore) = log(
                host,
                Record::Edit {
                    kind: lh_core::record::EditKind::Compaction,
                    frame: None,
                    messages,
                },
            ) {
                error = restore;
                own = false;
            }
        }
        let result = Err(error);
        host.observe(Event::Compacted {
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
    use lh_core::conversation::{Call, Status, ToolResult};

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
        let user = || text(Role::User, "u");
        let compacted = [system.clone(), prompt(), summary.clone()];
        for (messages, needs) in [
            (vec![system.clone()], false),
            (vec![system.clone(), user()], true),
            (compacted.to_vec(), false),
            // The resume prompt is the harness's own, so it is nothing to compact.
            (
                [&compacted[..], std::slice::from_ref(&resume)].concat(),
                false,
            ),
            (
                [&compacted[..], &[resume, text(Role::Assistant, "a")]].concat(),
                false,
            ),
            ([&compacted[..], &[user()]].concat(), true),
        ] {
            assert_eq!(fresh(&messages), needs, "{messages:?}");
        }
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
