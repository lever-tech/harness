//! Compaction replaces only model context. Summary requests are transient;
//! the sole durable context change is a successful Compaction edit.
use crate::{Engine, Run, host::Host, model::log};
use lh_core::{
    compaction::estimate,
    conversation::{Message, Prompt, Role},
    error::{Error, Fact, Result},
    event::Event,
    history::History,
    record::{EditKind, Entry, Failure, Record},
};

impl Engine {
    /// Check before a request, after a batch and before inserting more input.
    /// Failure stops the turn; the original context is never sent blindly.
    pub fn auto_compact(&self, host: &mut dyn Host, run: &mut Run, incoming: u64) -> Result<()> {
        let full = self
            .settings
            .profile
            .compact_threshold
            .is_some_and(|limit| {
                host.history().context_tokens().saturating_add(incoming) >= u64::from(limit.0)
            });
        if full && fresh(host.history()) {
            self.summarize(host, run, None)?;
        }
        self.ensure_fits(host.history(), incoming)
    }

    pub fn compact(&self, host: &mut dyn Host, run: &mut Run, focus: Option<&str>) -> Result<()> {
        if !fresh(host.history()) {
            return Err(Error::new("NothingToCompact"));
        }
        self.summarize(host, run, focus)
    }

    fn ensure_fits(&self, history: &History, incoming: u64) -> Result<()> {
        if self
            .window()
            .is_some_and(|window| history.context_tokens().saturating_add(incoming) >= window)
        {
            return Err(paused());
        }
        Ok(())
    }

    fn window(&self) -> Option<u64> {
        self.settings.profile.context_tokens.map(|window| {
            u64::from(window.0).saturating_sub(
                self.settings
                    .profile
                    .max_tokens
                    .map_or(0, |tokens| u64::from(tokens.0)),
            )
        })
    }

    fn summarize(&self, host: &mut dyn Host, run: &mut Run, focus: Option<&str>) -> Result<()> {
        run.request_failed = false;
        host.observe(Event::Compacting)?;
        let result = self.summary_edit(host, run, focus);
        let failure = Failure::of(&result);
        // This event ends the live phase. The edit, not a lifecycle notice,
        // holds the successful checkpoint in chronological history.
        host.observe(Event::Compacted { failure })?;
        result
    }

    fn summary_edit(&self, host: &mut dyn Host, run: &mut Run, focus: Option<&str>) -> Result<()> {
        if host.failed() {
            return Err(Error::new("LogFailed"));
        }
        let policy = &self.settings.profile.compaction;
        let mut instruction = self.settings.prompts.compact.clone();
        if let Some(focus) = focus.filter(|focus| !focus.trim().is_empty()) {
            instruction += "\n\nAdditional focus from the user:\n";
            instruction += focus;
        }
        if instruction.len() > lh_core::conversation::PROMPT_LIMIT {
            return Err(Error::new("SummaryPromptLimit"));
        }
        let prompt = Message::text(Role::User, instruction);
        let mut reduced = false;
        let summary = loop {
            let original = &host.history().messages;
            let mut input = policy.input(original, reduced)?;
            if reduced && input == *original {
                return Err(paused());
            }
            let overhead = host
                .history()
                .frame
                .as_ref()
                .map_or(0, lh_core::compaction::overhead);
            let tokens = if reduced {
                estimate(&input).saturating_add(overhead)
            } else {
                host.history().context_tokens()
            }
            .saturating_add(estimate(std::slice::from_ref(&prompt)));
            input.push(prompt.clone());
            if self.window().is_some_and(|window| tokens >= window) {
                if reduced {
                    return Err(paused());
                }
                reduced = true;
                continue;
            }
            match self.call_context(host, run, Some(&input)) {
                Ok(response) => break response.message,
                Err(error) if !reduced && overflow(&error) => reduced = true,
                Err(error) => return Err(error.during("compaction; context unchanged")),
            }
        };
        if !summary.tool_calls.is_empty() {
            return Err(Error::new("SummaryToolCall"));
        }
        let content = summary
            .content
            .filter(|content| !content.trim().is_empty())
            .ok_or(Error::new("EmptySummary"))?;
        // Provider replay and reasoning describe the summary request, not the
        // new projection. Only the summary's text becomes a checkpoint.
        let mut checkpoint = Message::text(Role::Assistant, content);
        checkpoint.prompt = Some(Prompt::Checkpoint);
        let history = host.history();
        let kept = policy.kept(&history.messages)?;
        let mut projected = vec![history.messages[0].clone(), checkpoint.clone()];
        projected.extend(kept.iter().map(|index| history.messages[*index].clone()));
        let before = history.context_tokens();
        let after = estimate(&projected).saturating_add(
            history
                .frame
                .as_ref()
                .map_or(0, lh_core::compaction::overhead),
        );
        let mut entries = vec![
            Entry::Keep(history.sources[0]),
            Entry::New(Box::new(checkpoint)),
        ];
        entries.extend(
            kept.into_iter()
                .map(|index| Entry::Keep(history.sources[index])),
        );
        history.check_sendable(&entries)?;
        log(
            host,
            Record::Edit {
                kind: EditKind::Compaction,
                tokens: Some([before, after]),
                frame: None,
                messages: entries,
            },
        )
    }
}

fn paused() -> Error {
    Error::new("ContextTooLarge").with(Fact::Reason(
        "context does not fit; reduce the input, edit the context, or select a larger-window profile before continuing".into()
    ))
}

fn overflow(error: &Error) -> bool {
    if matches!(error.name(), "ContextTooLarge" | "ContextLengthExceeded") {
        return true;
    }
    error.facts().iter().any(|fact| {
        let reason = match fact {
            Fact::Reason(reason) | Fact::Detail(_, reason) => reason.to_ascii_lowercase(),
            _ => return false,
        };
        reason.contains("context")
            && ["length", "window", "exceed", "too long"]
                .iter()
                .any(|word| reason.contains(word))
    })
}

/// Retained tail messages predate the checkpoint. They are not new work and
/// cannot trigger an endless series of summaries of the same projection.
fn fresh(history: &History) -> bool {
    let checkpoint = history
        .messages
        .iter()
        .zip(&history.sources)
        .filter(|(message, _)| message.prompt == Some(Prompt::Checkpoint))
        .map(|(_, source)| source.end)
        .max()
        .unwrap_or(0);
    history
        .messages
        .iter()
        .zip(&history.sources)
        .any(|(message, source)| {
            source.end > checkpoint
                && (message.typed() || matches!(message.role, Role::Tool | Role::Assistant))
        })
}
