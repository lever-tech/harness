//! Finding a place in the session by what stands there.
//!
//! Search is the one menu over the session's lines: each line of each
//! prompt, answer, thought, call and note is an item, the query leaves
//! those that hold every word typed, and the one chosen is gone to. It is
//! `grep` with a cursor: no pattern language and no mode of its own.
//!
//! All of the session is searched. What the window lacks is read back
//! while the menu is open, and listed as it comes.
use super::{
    App,
    menus::{Choice, Stage, item},
};
use crate::{
    command::Focus,
    menu::{Item, Menu},
    outline::Shape,
    page::{self, lines::Lines},
};
use lh_session::record::Seq;

impl App {
    /// The lines of the session on screen, as a stage of the menu.
    pub(super) fn search(&mut self) -> Stage {
        let first = self.view.mirror.history().first();
        self.view.further = first > 0;

        Stage {
            menu: Menu::new(&title(first), self.lines()),
            text: None,
            sessions: false,
            search: Some(first),
        }
    }

    /// More of the history has come. An open search reads on until it has
    /// all of it, and lists anew each time there is twice as much: so a
    /// long session is listed a few times, not once a page.
    pub(super) fn searched(&mut self) {
        let Some(at) = self.menus.iter().position(|stage| stage.search.is_some()) else {
            return;
        };
        let first = self.view.mirror.history().first();
        self.view.further = first > 0;

        let listed = self.menus[at].search.unwrap_or(0);
        if listed == 0 || first > listed / 2 {
            return;
        }

        let items = self.lines();
        let stage = &mut self.menus[at];

        stage.search = Some(first);
        stage.menu.retitle(&title(first));
        stage.menu.relist(items, |a, b| match (a, b) {
            (Choice::Line { key: a, line: m }, Choice::Line { key: b, line: n }) => {
                a == b && m == n
            }
            _ => false,
        });
    }

    /// Every line of the session that says something, the latest block
    /// first: what is looked for is most often what was just there.
    fn lines(&self) -> Vec<Item<Choice>> {
        let blocks = page::blocks(&self.view.mirror, self.zoom);
        let content = Lines::new(&self.view.mirror, &self.env);
        let mut items = Vec::new();

        for block in blocks.iter().rev() {
            // A list is what is in it, and a turn's end holds no words.
            let holds = !matches!(block.shape, Shape::Group { .. })
                && !matches!(block.key, page::Key::Footer(_));
            if !holds {
                continue;
            }

            let kind = content.kind(&block.key);
            let source = content.source(&block.key);
            let lines = source.lines().map(str::trim).enumerate();

            for (line, text) in lines.filter(|(_, text)| !text.is_empty()) {
                let key = block.key;

                items.push(item(kind, text, String::new(), Choice::Line { key, line }));
            }
        }

        items
    }

    /// Puts the cursor on the block `key`, opening every list it is in and
    /// the block itself, and brings the first of its rows that holds
    /// `word` in sight.
    pub(super) fn reveal(&mut self, key: page::Key, word: &str) {
        let blocks = page::blocks(&self.view.mirror, self.zoom);
        let Some(at) = blocks.iter().position(|block| block.key == key) else {
            return;
        };

        // Itself, then each list around the one before.
        let mut within = blocks[at].depth + 1;

        for block in blocks[..=at].iter().rev() {
            if block.depth >= within {
                continue;
            }
            within = block.depth;

            if !self.view.outline.is_open(block) {
                self.view.outline.toggle(block.key);
            }
        }

        self.view.base = Focus::History;
        self.lay();
        self.view.outline.go(key);

        // The block may be taller than the screen: its head is in sight
        // now, and the row looked for may be far below it.
        let word = word.to_lowercase();
        let rows = self.view.outline.rows();
        let holds = |row: &crate::outline::Row<page::Key, lh_front::Line>| {
            let text = row.line().map(lh_front::Line::text);

            row.key == key && text.is_some_and(|text| text.to_lowercase().contains(&word))
        };

        let (top, height) = (self.view.outline.top(), self.view.rows);
        if let Some(row) = rows.iter().position(holds).filter(|_| !word.is_empty())
            && row >= top + height
        {
            let down = row - top - height / 3;

            self.view
                .outline
                .scroll(isize::try_from(down).unwrap_or(isize::MAX));
        }
    }
}

/// What the menu is called: while the history is read back, from where.
fn title(first: Seq) -> String {
    match first {
        0 => "search".into(),
        _ => format!("search · reading back, at record {first}"),
    }
}
