//! Clipboard text comes from recorded sources, never the screen layout.
use super::{App, Intent};
use crate::page::{self, lines::Lines};

/// The largest block sent to a clipboard, measured in UTF-8 bytes after joining lines.
const COPY_LIMIT: usize = 100_000;

impl App {
    /// Joins nonempty sources in the selected subtree, leaving interior text unchanged.
    pub(super) fn copy(&mut self, intents: &mut Vec<Intent>) {
        let Some(key) = self.view.outline.cursor() else {
            return;
        };
        let blocks = page::blocks(&self.view.mirror, self.zoom);
        let Some(at) = blocks.iter().position(|block| block.key == key) else {
            return;
        };
        let depth = blocks[at].depth;
        let end = blocks[at + 1..]
            .iter()
            .position(|block| block.depth <= depth);
        let end = end.map_or(blocks.len(), |offset| at + 1 + offset);
        let blocks = &blocks[at..end];
        let content = Lines::new(&self.view.mirror, &self.env);
        let sources: Vec<_> = blocks
            .iter()
            .map(|block| content.source(&block.key))
            .filter(|source| !source.is_empty())
            .collect();
        let joined = sources.join("\n\n");
        let text = joined.trim_end();
        if text.is_empty() {
            return;
        }
        if text.len() > COPY_LIMIT {
            self.tell(format!("too large to copy: {} bytes", text.len()));
            return;
        }

        self.tell(format!(
            "copied {}",
            page::count(text.lines().count(), "line")
        ));
        intents.push(Intent::Copy(text.into()));
    }
}
