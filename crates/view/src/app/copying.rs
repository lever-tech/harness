//! Clipboard text comes from recorded sources, never the screen layout.
use super::{App, Intent};
use crate::page;

/// The largest block sent to a clipboard, measured in UTF-8 bytes after joining lines.
const COPY_LIMIT: usize = 100_000;

impl App {
    /// The selected block and all that is in it, as recorded: the sources
    /// that say something, a blank line between them. None when they say
    /// nothing.
    pub(super) fn selected(&self) -> Option<String> {
        let key = self.view.outline.cursor()?;
        let blocks = self.blocks();
        let at = blocks.iter().position(|block| block.key == key)?;

        let depth = blocks[at].depth;
        let end = blocks[at + 1..]
            .iter()
            .position(|block| block.depth <= depth);
        let end = end.map_or(blocks.len(), |offset| at + 1 + offset);

        let blocks = &blocks[at..end];
        let content = self.content();
        let sources: Vec<_> = blocks
            .iter()
            .map(|block| content.source(&block.key))
            .filter(|source| !source.is_empty())
            .collect();

        let joined = sources.join("\n\n");
        let text = joined.trim_end();

        (!text.is_empty()).then(|| text.to_owned())
    }

    /// Puts the selected block on the clipboard.
    pub(super) fn copy(&mut self, intents: &mut Vec<Intent>) {
        let Some(text) = self.selected() else {
            return;
        };

        if text.len() > COPY_LIMIT {
            self.tell(format!("too large to copy: {} bytes", text.len()));
            return;
        }

        self.tell(format!(
            "copied {}",
            page::count(text.lines().count(), "line")
        ));
        intents.push(Intent::Copy(text));
    }
}
