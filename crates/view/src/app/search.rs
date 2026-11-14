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
    command::{Focus, Way},
    menu::{Item, Menu},
    outline::Shape,
    page,
};
use lh_session::record::Seq;
use std::collections::BTreeSet;

impl App {
    /// The lines of the session on screen, as a stage of the menu.
    pub(super) fn search(&mut self) -> Stage {
        let first = self.view.mirror.history().first();
        self.view.further = first > 0;

        Stage {
            menu: Menu::new(&title(first), self.lines()),
            text: None,
            held: None,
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
        let blocks = self.blocks();
        let content = self.content();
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

    /// Goes to the next block, `way` from the cursor, that holds what was
    /// last searched for. With nothing searched for yet, asks for it.
    pub(super) fn again(&mut self, way: Way) {
        if self.sought.trim().is_empty() {
            let stage = self.search();

            return self.menus.push(stage);
        }

        let query = self.sought.to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();

        let holding: BTreeSet<page::Key> = (self.lines().into_iter())
            .filter(|item| item.holds(&words))
            .filter_map(|item| match item.value {
                Choice::Line { key, .. } => Some(key),
                _ => None,
            })
            .collect();

        let blocks = self.blocks();
        let cursor = self.view.outline.cursor();
        let at = blocks.iter().position(|block| Some(block.key) == cursor);
        let holds = |block: &&crate::outline::Block<page::Key>| holding.contains(&block.key);

        let next = match (way, at) {
            (Way::On, Some(at)) => blocks[at + 1..].iter().find(holds),
            (Way::Back, Some(at)) => blocks[..at].iter().rev().find(holds),
            (_, None) => blocks.iter().rev().find(holds),
        };

        match (next, way) {
            (Some(block), _) => self.reveal(block.key),
            (None, Way::On) => self.tell("no more below".into()),
            (None, Way::Back) => self.tell("no more above".into()),
        }
    }

    /// Puts the cursor on the block `key`, opening every list it is in and
    /// the block itself, and brings in sight the first of its rows that
    /// holds what was searched for: its longest word, the likeliest to be
    /// the one meant.
    pub(super) fn reveal(&mut self, key: page::Key) {
        let word = self.sought.split_whitespace().max_by_key(|word| word.len());
        let word = word.unwrap_or_default().to_lowercase();

        let blocks = self.blocks();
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
