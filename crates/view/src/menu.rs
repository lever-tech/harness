//! The one menu: a line to type on, and a list it filters.
//!
//! The palette, a command's argument, the points a rewind can go back to
//! and a confirmation are all this one thing, and differ only in what they
//! list. It takes the whole screen for one choice and is gone. It does not
//! know what its items mean: whoever opens it says what to list, and acts
//! on the one chosen. With nothing to list, what was typed is the choice.
use crate::{command::Way, composer::Composer, composer_paint};
use lh_front::{Line, keys::Key, line::Style, width::columns};

/// The widest a column of names is, so that what stands after it lines up.
const NAMES: usize = 24;

/// One choice.
pub struct Item<T> {
    /// What it is called. The query is matched against this and `about`.
    pub name: String,
    /// What it is or does, in a few words.
    pub about: String,
    /// What stands at the right edge: a command's keys.
    pub aside: String,
    pub value: T,
}

pub struct Menu<T> {
    title: String,
    query: Composer,
    items: Vec<Item<T>>,
    /// The items the query leaves, in the order shown.
    left: Vec<usize>,
    /// The chosen one's place in `left`.
    at: usize,
    /// The first of `left` on screen.
    top: usize,
    /// The first item row of the last screen.
    first: usize,
    /// The number of item rows on the last screen.
    shown: usize,
}

impl<T> Menu<T> {
    pub fn new(title: &str, items: Vec<Item<T>>) -> Self {
        let mut menu = Self {
            title: title.into(),
            query: Composer::new(),
            items,
            left: Vec::new(),
            at: 0,
            top: 0,
            first: 0,
            shown: 0,
        };

        menu.filter();
        menu
    }

    /// The menu with `text` typed already.
    pub fn typed(mut self, text: &str) -> Self {
        // What does not fit a draft does not fit here: it stays empty.
        let _ = self.query.set(text.into());

        self.filter();
        self
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    /// What was typed.
    pub fn query(&self) -> &str {
        self.query.text()
    }

    /// The item the cursor is on, if the query leaves any.
    pub fn chosen(&self) -> Option<&T> {
        let item = self.left.get(self.at)?;

        Some(&self.items[*item].value)
    }

    /// A key no binding took: it edits the query.
    pub fn key(&mut self, key: Key) {
        let before = self.query.text().to_owned();

        self.query.key(key);
        if self.query.text() != before {
            self.filter();
        }
    }

    pub fn paste(&mut self, text: &str) {
        if self.query.paste(text).is_ok() {
            self.filter();
        }
    }

    /// Lists `items` instead, under the query as it is typed. The cursor
    /// stays on the item that is the `same` as the one it was on, if that
    /// is still listed.
    pub fn relist(&mut self, items: Vec<Item<T>>, same: impl Fn(&T, &T) -> bool) {
        let old = std::mem::replace(&mut self.items, items);
        let was = self.left.get(self.at).map(|item| &old[*item].value);
        let (at, top) = (self.at, self.top);

        self.filter();

        let now = was.and_then(|was| {
            let mut left = self.left.iter();
            left.position(|item| same(&self.items[*item].value, was))
        });
        self.at = now.unwrap_or(at.min(self.left.len().saturating_sub(1)));
        self.top = top;
    }

    /// Moves the cursor by one, and stops at either end.
    pub fn step(&mut self, way: Way) {
        self.at = match way {
            Way::Back => self.at.saturating_sub(1),
            Way::On => (self.at + 1).min(self.left.len().saturating_sub(1)),
        };
    }

    /// Gives the first item row on the last screen, after the query and its border.
    pub fn first_row(&self) -> usize {
        self.first
    }

    /// Selects an item on a row of the last screen, ignoring query and empty rows.
    pub fn hit(&mut self, row: usize) -> bool {
        let Some(offset) = row
            .checked_sub(self.first)
            .filter(|offset| *offset < self.shown)
        else {
            return false;
        };
        let at = self.top + offset;
        if at >= self.left.len() {
            return false;
        }

        self.at = at;
        true
    }

    /// Makes the query the chosen item's name.
    pub fn complete(&mut self) {
        let Some(item) = self.left.get(self.at) else {
            return;
        };
        let name = self.items[*item].name.clone();

        if self.query.set(name).is_ok() {
            self.filter();
        }
    }

    /// An item is left when it holds every word typed, whatever the case.
    /// Those whose name begins with the first word come first; the order is
    /// otherwise the one given.
    fn filter(&mut self) {
        let query = self.query.text().to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        let first = words.first().copied().unwrap_or_default();

        let (mut begins, mut holds) = (Vec::new(), Vec::new());

        for (index, item) in self.items.iter().enumerate() {
            let name = item.name.to_lowercase();
            let text = format!("{name} {}", item.about.to_lowercase());

            if !words.iter().all(|word| text.contains(word)) {
                continue;
            }
            match name.starts_with(first) {
                true => begins.push(index),
                false => holds.push(index),
            }
        }

        begins.extend(holds);
        self.left = begins;
        self.at = 0;
        self.top = 0;
    }

    /// The whole screen: the title on a border, the query under it, then
    /// the list. With them, where the caret is: row and column, from 0.
    pub fn screen(&mut self, width: u16, height: u16) -> (Vec<Line>, Option<(u16, u16)>) {
        let most = (height / 3).max(1);
        let laid = self.query.lay(width, most);
        let rows = u16::try_from(laid.total_rows)
            .unwrap_or(most)
            .clamp(1, most);

        let title = Line::new(Style::Secondary, &format!("─ {} ", self.title));
        let typed = composer_paint::paint(&laid, width, rows, &title, &Line(Vec::new()));

        let (width, height) = (usize::from(width), usize::from(height));
        let room = height.saturating_sub(typed.lines.len());

        // The cursor stays in sight.
        self.top = self.top.min(self.at);
        if room > 0 && self.at >= self.top + room {
            self.top = self.at + 1 - room;
        }

        let names = self.left.iter().map(|item| &self.items[*item]);
        let names = names
            .filter(|item| !item.about.is_empty())
            .map(|item| columns(&item.name))
            .max();
        let names = names.unwrap_or(0).min(NAMES);

        self.first = typed.lines.len().min(height);
        self.shown = self.left.len().saturating_sub(self.top).min(room);

        let mut lines = typed.lines;
        let shown = self.left.iter().enumerate().skip(self.top).take(room);
        lines.extend(shown.map(|(at, item)| row(&self.items[*item], at == self.at, names, width)));
        lines.resize_with(height, || Line(Vec::new()));
        lines.truncate(height);

        (lines, typed.cursor)
    }
}

/// One item on one line: its name, what it is, and at the right edge its
/// aside, which gives way first when the line is too narrow.
fn row<T>(item: &Item<T>, chosen: bool, names: usize, width: usize) -> Line {
    let style = |style| if chosen { Style::Badge } else { style };

    // A name is one line, whatever it was taken from.
    let name = item.name.lines().next().unwrap_or_default();
    let mut line = Line::new(style(Style::Plain), name);

    if !item.about.is_empty() {
        let gap = names.saturating_sub(columns(name)) + 2;
        let about = format!("{}{}", " ".repeat(gap), item.about);

        line.0.extend(Line::new(style(Style::Secondary), &about).0);
    }

    let aside = Line::new(style(Style::Secondary), &item.aside);
    let (taken, wanted) = (columns(&line.text()), columns(&aside.text()));

    if wanted == 0 || taken + 2 + wanted > width {
        return line.clip(width);
    }

    let gap = " ".repeat(width - taken - wanted);
    line = line.and(style(Style::Secondary), gap);
    line.0.extend(aside.0);
    line
}
