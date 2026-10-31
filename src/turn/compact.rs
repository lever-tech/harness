//! Compaction: one summary response without tool execution, then an edit
//! that only deletes. It keeps the system prompt, the compaction prompt, and
//! the summary. Automatic mid-turn compaction sends the resume prompt; an
//! explicit compaction stops unless the user submitted more work.
use super::{Event, Failure, Turn};
use crate::error::{Error, Result};
use lh_core::conversation::{Message, Prompt, Role};
use lh_core::{record::Entry, record::Record};

impl Turn<'_, '_> {
    /// Compacts once the last response reached `compact_threshold`. `resume`
    /// sends the resume prompt so the turn goes on after the summary; without
    /// it the summary is the turn's last word. A failure of the compaction
    /// itself is reported and the turn goes on; it is not retried in this
    /// turn. A cancel or a failed log write stops the turn.
    ///
    /// Called after a batch, and once at the start of a prompt turn: a reply
    /// that ends a turn leaves no batch behind it, so the check happens one
    /// turn later, before the next user message rather than after it.
    pub(super) fn auto_compact(&mut self, resume: bool) -> Result<()> {
        // Nothing new since the last summary is nothing to compact: a no-op,
        // not the failure the explicit `/compact` reports.
        if self.compaction_failed || !self.full() || !fresh(&self.session.history.messages) {
            return Ok(());
        }
        // A compaction that failed on its own was reported and changed
        // nothing: the turn goes on.
        let summarized = self.summarize(self.cfg.prompts.compact.clone())?.is_ok();
        self.compaction_failed = !summarized;
        if summarized && resume {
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
            |last: lh_core::usage::Usage| last.prompt_tokens.saturating_add(last.completion_tokens);
        last.is_some_and(|last| tokens(last) >= u64::from(limit.0))
    }
    /// Sends `prompt` as a user message and keeps its summary. On failure
    /// the active conversation is restored; request accounting stays logged.
    pub(super) fn compact(&mut self, prompt: String) -> Result<()> {
        if !fresh(&self.session.history.messages) {
            return Err(Error::new("NothingToCompact"));
        }
        self.summarize(prompt)?
    }
    /// The inner error is a compaction that failed on its own: by its
    /// request, with an empty summary, or a reply that asks to run tools. The
    /// outer one stops the turn: a cancellation, or failure to write or report
    /// the history.
    /// The active conversation is restored when the log remains writable.
    fn summarize(&mut self, prompt: String) -> Result<Result<()>> {
        self.request_failed = false;
        let before = self.session.history.messages.len();
        let mut message = Message::text(Role::User, prompt);
        message.prompt = Some(Prompt::Compact);
        self.emit(Event::Compacting)?;
        let result = self.record(message).and_then(|()| {
            let response = self.respond()?;
            // Keep the request frame and declared tools unchanged, but never
            // execute summary calls or record them as possibly performed.
            if !response.message.tool_calls.is_empty() {
                return Err(Error::new("SummaryToolCall"));
            }
            self.record(response.message)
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
        let mut error = match result {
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
        let mut own = !self.session.journal.failed
            && match error.name() {
                Error::CANCELLED => false,
                "EmptySummary" | "SummaryToolCall" => true,
                _ => self.request_failed,
            };
        // A failed write admits no rollback: preserve its original error.
        // Otherwise restore the conversation before the prompt. A restore
        // failure is fatal too, but still ends the compaction activity.
        if !self.session.journal.failed && self.session.history.messages.len() > before {
            let messages = (0..before).map(Entry::Keep).collect();
            if let Err(restore) = self.log(Record::Edit { messages }) {
                error = restore;
                own = false;
            }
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
    fn a_failed_log_stops_compaction_without_a_request_or_history_change() {
        use crate::{
            cancel::Flag,
            clock::Clock,
            config::Config,
            mcp::Servers,
            turn::{Sink, Task},
        };
        use lh_testkit::{config, tempdir, write};
        use serde_json::json;
        let tmp = tempdir();
        let path = tmp.path().join("config");
        write(
            &path,
            config(json!({"endpoint":"http://127.0.0.1:1","model":"fixture","allow_http":true})),
        );
        let cfg = Config::load(&path, None).unwrap();
        let flag = Flag::new(false);
        let clock = Clock::test(None);
        let servers = Servers::new(clock.clone());
        let host = crate::runtime::Host::new(None, clock.clone()).unwrap();
        let mut events = Vec::new();
        let mut emit = |event| {
            events.push(serde_json::to_value(event).unwrap());
            Ok(())
        };
        let mut sink = Sink {
            faulted: false,
            warming: None,
            origin: None,
            spawn: host.spawn(),
            live: None,
            incarnation: None,
            run: 0,
            emit: &mut emit,
            approve: None,
            servers: &servers,
            sessions: None,
            queued: None,
            seen: None,
            done_at: None,
            end: None,
        };
        let session = tmp.path().join("session");
        let task = Task::Prompt("work".into());
        let mut log = None;
        let mut turn =
            Turn::open(&cfg, &task, &session, &mut log, &mut sink, &flag, &clock).unwrap();
        turn.record(text(Role::User, "work")).unwrap();
        turn.record(text(Role::Assistant, "answer")).unwrap();
        let before = serde_json::to_value(&turn.session.history.messages).unwrap();
        turn.session.journal.failed = true;
        assert_eq!(
            turn.compact("summarize".into()).unwrap_err().name(),
            "LogFailed"
        );
        assert_eq!(
            serde_json::to_value(&turn.session.history.messages).unwrap(),
            before
        );
        drop(turn);
        assert!(
            events
                .iter()
                .any(|e| e["type"] == "compacted" && e["error"] == "LogFailed")
        );
        assert!(!events.iter().any(|e| e["type"] == "attempt"));
    }

    #[test]
    fn a_rollback_reporting_failure_is_fatal_and_ends_compaction() {
        use crate::{
            cancel::Flag,
            clock::Clock,
            config::Config,
            mcp::Servers,
            turn::{Sink, Task},
        };
        use lh_testkit::{Peer, config, tempdir, write};
        use serde_json::json;
        let tmp = tempdir();
        let peer = Peer::start(vec![
            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        ]);
        let path = tmp.path().join("config");
        write(
            &path,
            config(json!({"endpoint":peer.url,"model":"fixture","allow_http":true})),
        );
        let cfg = Config::load(&path, None).unwrap();
        let flag = Flag::new(false);
        let clock = Clock::test(None);
        let servers = Servers::new(clock.clone());
        let host = crate::runtime::Host::new(None, clock.clone()).unwrap();
        let mut events = Vec::new();
        let mut emit = |event| {
            let restoring = matches!(&event, Event::Record(Record::Edit { .. }));
            events.push(serde_json::to_value(event).unwrap());
            if restoring {
                Err(Error::new("RestoreReportingFailed"))
            } else {
                Ok(())
            }
        };
        let mut sink = Sink {
            faulted: false,
            warming: None,
            origin: None,
            spawn: host.spawn(),
            live: None,
            incarnation: None,
            run: 0,
            emit: &mut emit,
            approve: None,
            servers: &servers,
            sessions: None,
            queued: None,
            seen: None,
            done_at: None,
            end: None,
        };
        let session = tmp.path().join("session");
        let task = Task::Prompt("work".into());
        let mut log = None;
        let mut turn =
            Turn::open(&cfg, &task, &session, &mut log, &mut sink, &flag, &clock).unwrap();
        turn.log(Record::Started { at_ms: 1 }).unwrap();
        turn.record(text(Role::User, "work")).unwrap();
        let before = serde_json::to_value(&turn.session.history.messages).unwrap();
        // A request failure would normally be recoverable. Failure to report
        // its rollback must instead be fatal, even though the log is writable.
        assert_eq!(
            turn.summarize("summarize".into()).unwrap_err().name(),
            "RestoreReportingFailed"
        );
        assert!(!turn.session.journal.failed);
        assert_eq!(
            serde_json::to_value(&turn.session.history.messages).unwrap(),
            before
        );
        drop(turn);
        let persisted = crate::session::history(&session, &flag).unwrap();
        assert_eq!(serde_json::to_value(&persisted.messages).unwrap(), before);
        assert!(
            events
                .iter()
                .any(|e| e["type"] == "compacted" && e["error"] == "RestoreReportingFailed")
        );
        assert_eq!(peer.finish().len(), 1);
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
