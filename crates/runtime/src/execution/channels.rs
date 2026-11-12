//! These channels carry borrowed native I/O only. Run identity, policy and completion
//! state live on the engine adapter, never in an event sink or controller facade.
use super::*;
pub(crate) struct Channels<'a, 'resources> {
    pub(crate) mailbox: Option<&'a mut crate::Mailbox>,
    pub(crate) emit: &'a mut dyn FnMut(Event) -> Result<()>,
    pub(crate) servers: &'resources Servers,
    pub(crate) sessions: Option<&'resources Path>,
    pub(crate) end: Option<&'resources std::sync::atomic::AtomicU64>,
    #[cfg(test)]
    pub(crate) commands: Option<&'resources FixtureCommands>,
}
impl<'resources> Channels<'_, 'resources> {
    pub(crate) fn reborrow(&mut self) -> Channels<'_, 'resources> {
        Channels {
            mailbox: self.mailbox.as_deref_mut(),
            emit: &mut *self.emit,
            servers: self.servers,
            sessions: self.sessions,
            end: self.end,
            #[cfg(test)]
            commands: self.commands,
        }
    }
}
pub(super) fn report(
    live: Option<&Live>,
    emit: &mut dyn FnMut(Event) -> Result<()>,
    event: Event,
) -> Result<()> {
    if let Some(live) = live {
        match &event {
            Event::Requested => live.append(Kind::State {
                name: Phase::Requested,
            }),
            Event::Generating => live.append(Kind::State {
                name: Phase::Generating,
            }),
            // The text streamed so far is not kept: the line is a phase change, and the reader
            // drops what it showed.
            Event::Dropped => live.append(Kind::State {
                name: Phase::Dropping,
            }),
            Event::Compacting => live.append(Kind::State {
                name: Phase::Compacting,
            }),
            Event::Compacted { removed, failure } => live.append(Kind::Compacted {
                removed: *removed,
                failure: failure.clone(),
            }),
            Event::Text { content } => live.append(Kind::Delta {
                kind: Chunk::Text,
                content: content.clone(),
                elapsed_ms: None,
            }),
            Event::Reasoning {
                content,
                elapsed_ms,
            } => live.append(Kind::Delta {
                kind: Chunk::Reasoning,
                content: content.clone(),
                elapsed_ms: Some(*elapsed_ms),
            }),
            // Warnings may echo provider text, so they never enter the live lines. A note belongs
            // to a view's status line, a reset to its reader, and a record has its canonical
            // journal representation.
            Event::Status { .. }
            | Event::Warning { .. }
            | Event::Note { .. }
            | Event::Reset
            | Event::Record(_) => {}
        }
    }
    emit(event)
}
