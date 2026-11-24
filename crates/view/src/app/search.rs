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
    menus::{Choice, Stage, StageKind, item},
    view::Fetch,
};
use crate::{
    command::{Focus, Way},
    menu::{Item, Menu},
    outline::{Row, Shape},
    page,
};
use lh_front::Line;
use lh_session::record::Seq;

impl App {
    /// The lines of the session on screen, as a stage of the menu.
    pub(super) fn search(&mut self) -> Stage {
        let first = self.view.mirror.history().first();
        self.view.fetch = if first > 0 { Fetch::Page } else { Fetch::None };

        Stage {
            menu: Menu::new(&title(first), self.lines()),
            kind: StageKind::Search { listed: first },
        }
    }

    /// More of the history has come. An open search reads on until it has
    /// all of it, and lists anew each time there is twice as much: so a
    /// long session is listed a few times, not once a page.
    pub(super) fn searched(&mut self) {
        let Some((at, listed)) = self
            .menus
            .iter()
            .enumerate()
            .find_map(|(at, stage)| match stage.kind {
                StageKind::Search { listed } => Some((at, listed)),
                _ => None,
            })
        else {
            return;
        };
        let first = self.view.mirror.history().first();
        self.view.fetch = if first > 0 { Fetch::Page } else { Fetch::None };
        if listed == 0 || first > listed / 2 {
            return;
        }

        let items = self.lines();
        let stage = &mut self.menus[at];

        stage.kind = StageKind::Search { listed: first };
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
            if !searchable(block) {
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

        let blocks = self.blocks();
        let content = self.content();
        let cursor = self.view.outline.cursor();
        let at = blocks.iter().position(|block| Some(block.key) == cursor);
        let holds = |block: &&crate::outline::Block<page::Key>| {
            if !searchable(block) {
                return false;
            }
            let kind = content.kind(&block.key);
            let needed: Vec<&str> = words
                .iter()
                .copied()
                .filter(|word| !kind.contains(*word))
                .collect();

            content
                .source(&block.key)
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .any(|line| {
                    if needed.is_empty() {
                        return true;
                    }
                    let lower = line.to_lowercase();

                    needed.iter().all(|word| lower.contains(*word))
                })
        };

        let next = match (way, at) {
            (Way::On, Some(at)) => blocks[at + 1..].iter().find(holds),
            (Way::Back, Some(at)) => blocks[..at].iter().rev().find(holds),
            (_, None) => blocks.iter().rev().find(holds),
        };
        let next = next.map(|block| block.key);

        match (next, way) {
            (Some(key), _) => self.reveal(key, None),
            (None, Way::On) => self.tell("no more below".into()),
            (None, Way::Back) => self.tell("no more above".into()),
        }
    }

    /// The line `at` of the block `key`, as the search listed it: its text,
    /// trimmed, or none where the record no longer holds it.
    pub(super) fn source_line(&self, key: page::Key, at: usize) -> Option<String> {
        let source = self.content().source(&key);
        let line = source.lines().nth(at)?.trim().to_owned();

        Some(line)
    }

    /// Puts the cursor on the block `key`, opening every list it is in and
    /// the block itself, and brings in sight the line `line` of it that was
    /// chosen in the list, or, with none chosen, the first of its rows that
    /// holds what was searched for: its longest word, the likeliest to be
    /// the one meant.
    pub(super) fn reveal(&mut self, key: page::Key, line: Option<&str>) {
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
        // now, and the row come for may be far below it.
        let rows = self.view.outline.rows();
        let (top, height) = (self.view.outline.top(), self.view.rows);
        let row = line
            .and_then(|line| line_row(rows, key, line))
            .or_else(|| word_row(rows, key, &word));

        if let Some(row) = row.filter(|row| *row >= top + height) {
            let down = row - top - height / 3;

            self.view
                .outline
                .scroll(isize::try_from(down).unwrap_or(isize::MAX));
        }
    }
}

/// The row of `key` that shows the line `text` of it: a block's rows and its
/// source lines hold the same words, though a wrapped line comes in more than
/// one row and the marks around a heading or a table's cells are no words of
/// its own.
fn line_row(rows: &[Row<page::Key, Line>], key: page::Key, text: &str) -> Option<usize> {
    let line = words(text);
    let mut best = 0;
    let mut found = None;

    for (at, row) in rows.iter().enumerate() {
        if row.key != Some(key) {
            continue;
        }
        let Some(row) = row.line() else {
            continue;
        };
        let held = held(&words(&row.text()), &line);

        // The first row that holds as much of the line as any: a line the
        // block shows twice is gone to at the first of them.
        if held > best {
            best = held;
            found = Some(at);
        }
    }

    found
}

/// The first row of `key` that holds `word`, what was searched for.
fn word_row(rows: &[Row<page::Key, Line>], key: page::Key, word: &str) -> Option<usize> {
    if word.is_empty() {
        return None;
    }

    rows.iter().position(|row| {
        row.key == Some(key)
            && row
                .line()
                .is_some_and(|line| line.text().to_lowercase().contains(word))
    })
}

/// How many of the line's first words stand together in the row, in their
/// order: the row a wrapped line begins in holds the first of them.
fn held(row: &[String], line: &[String]) -> usize {
    let mut most = 0;

    for start in 0..row.len() {
        let together = row[start..]
            .iter()
            .zip(line)
            .take_while(|(row, line)| row == line)
            .count();

        most = most.max(together);
    }

    most
}

/// The words of a text, in one case: what stands between them is no word.
fn words(text: &str) -> Vec<String> {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Whether `block` holds searchable words: a list is what is in it, and a
/// turn's end holds no words.
fn searchable(block: &crate::outline::Block<page::Key>) -> bool {
    !matches!(block.shape, Shape::Group { .. }) && !matches!(block.key, page::Key::Footer(_))
}

/// What the menu is called: while the history is read back, from where.
fn title(first: Seq) -> String {
    match first {
        0 => "search".into(),
        _ => format!("search · reading back, at record {first}"),
    }
}
