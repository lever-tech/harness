//! Clipboard text comes from recorded sources, never the screen layout.
use super::{App, Intent};
use crate::{
    page::{self, Key},
    selection::COPY_LIMIT,
};
use lh_session::history::{End, Kind, Node, Part, Turn};

impl App {
    /// The last answer it gave, as recorded: the last text of an assistant
    /// message in the history on screen. A footer is a turn's ledger, never
    /// what was said.
    fn last_answer(&self) -> Option<Key> {
        let blocks = self.blocks();

        (blocks.iter().rev()).find_map(|block| match block.key {
            Key::Node(id) if id.part == Part::Text => Some(block.key),
            _ => None,
        })
    }

    /// Whether the answer the person is looking at is still arriving: the
    /// last turn has not ended, or its text is coming in. What it says is
    /// no record yet, so copying any other answer would name the wrong one.
    fn arriving(&self) -> bool {
        if !self.view.mirror.stream.text.is_empty() {
            return true;
        }

        last_turn(self.view.mirror.history().nodes())
            .is_some_and(|turn| matches!(turn.end, End::Open))
    }

    /// The block `key` and all that is in it, as recorded: the sources that
    /// say something, a blank line between them. None when they say nothing.
    pub(super) fn whole(&self, key: Key) -> Option<String> {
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

    /// Puts the last answer on the clipboard, as it was recorded.
    pub(super) fn copy(&mut self, intents: &mut Vec<Intent>) {
        if self.arriving() {
            self.tell_problem("not copied: the answer is still arriving".into());
            return;
        }

        let text = self.last_answer().and_then(|key| self.whole(key));

        let Some(text) = text else {
            self.tell_problem("nothing to copy: no answer was recorded".into());
            return;
        };

        if text.len() > COPY_LIMIT {
            self.tell_problem(format!("too large to copy: {} bytes", text.len()));
            return;
        }

        self.tell(format!(
            "copied {}",
            page::count(text.lines().count(), "line")
        ));
        intents.push(Intent::Copy(text));
    }
}

/// The last turn of the history, in reading order.
fn last_turn(nodes: &[Node]) -> Option<&Turn> {
    let mut found = None;

    for node in nodes {
        if let Kind::Turn(turn) = &node.kind {
            found = Some(&**turn);
        }
        if let Some(turn) = last_turn(&node.children) {
            found = Some(turn);
        }
    }

    found
}
