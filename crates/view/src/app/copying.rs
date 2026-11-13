//! Clipboard text uses the same outline and lines as an open history block.
use super::{App, Intent};
use crate::{
    outline::Outline,
    page::{self, lines::Lines},
};
use lh_front::Line;

/// The largest block sent to a clipboard, measured in UTF-8 bytes after joining lines.
const COPY_LIMIT: usize = 100_000;

impl App {
    /// Opens a separate layout of the selected subtree, leaving on-screen folds untouched.
    pub(super) fn copy(&mut self, intents: &mut Vec<Intent>) {
        let Some(key) = self.view.outline.cursor() else {
            return;
        };
        let blocks = page::blocks(&self.view.mirror);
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
        let mut outline = Outline::default();
        outline.fold_all(blocks, true);
        outline.lay(blocks, &content, usize::from(self.width), 0);

        let lines: Vec<String> = outline
            .rows()
            .iter()
            .map(|row| {
                let text = row.line().map(Line::text).unwrap_or_default();
                text.trim_end().to_owned()
            })
            .collect();
        let text = lines.join("\n");
        if text.len() > COPY_LIMIT {
            self.tell(format!("too large to copy: {} bytes", text.len()));
            return;
        }

        self.tell(format!("copied {} lines", lines.len()));
        intents.push(Intent::Copy(text));
    }
}
