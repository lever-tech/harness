//! The one menu: a line to type on, and a list it filters.
//!
//! The palette, a command's argument, the timeline's points and a
//! confirmation are all this one thing, and differ only in what they list.
//! It takes the whole screen for one choice: the query where the draft was,
//! and the results standing up from it at the foot of the screen. A tree can
//! fold under its chevrons, and the arrows go out of a row's branch or in
//! under what it holds; a query searches the whole tree and lists its
//! matches directly, the best against it at the foot of the list, where the
//! arrows stay the query's own.
//!
//! A list grows up from the query: the first of it stands against the query,
//! the rest climb away from it, and the cursor opens on that first one,
//! browsed upward. A tree's roots read up the same way, a branch at a time:
//! the branch that comes first stands against the query, each hanging what
//! it holds under it, and every branch opens closed. A timeline is the one
//! list that reads the other way, as the chat does: its first row at the
//! top, and the row the conversation is in against the query.
use crate::{composer::Composer, composer_paint};
use lh_front::{
    Line,
    keys::Key,
    line::{Style, safe},
    width::columns,
};
use lh_view::{command::Way, outline::Glyph};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

/// Which way a list reads from its query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reading {
    /// The first row stands against the query and the rest climb from it:
    /// the way every menu reads.
    Up,
    /// The first row stands at the top and the last against the query: the
    /// way the chat reads, which a timeline keeps.
    Down,
}

/// The widest a column of names is, so that what stands after it lines up:
/// this, or a third of a narrower screen. A name that does not fit inside it
/// stands in a column of its own.
const NAMES: usize = 24;

/// What a long `about` keeps at least, in columns, beside an aside.
const ABOUT: usize = 24;

/// One choice.
pub struct Item<T> {
    /// What it is called. The query is matched against all three texts.
    pub name: String,
    /// What it is or does, in a few words.
    pub about: String,
    /// What stands at the right edge: a command's keys.
    pub aside: String,
    /// How far beneath its root it stands, in a list that is a tree: 0 in
    /// every other list.
    pub depth: usize,
    pub value: T,
}

impl<T> Item<T> {
    /// The item standing `depth` rows beneath its root: what comes right
    /// after it, deeper than it, stands beneath it.
    pub fn at(mut self, depth: usize) -> Self {
        self.depth = depth;
        self
    }

    /// Whether it holds every one of `words`, which are in lower case: its
    /// three texts read as the one string they have always been read as, and
    /// nothing of that kept. A query is typed on every keystroke over a list
    /// as long as a session's lines, and only the rows a screen paints ask
    /// `matches` what of them to paint.
    fn holds(&self, words: &[&str]) -> bool {
        let text = format!("{} {} {}", self.name, self.about, self.aside).to_lowercase();

        words.iter().all(|word| text.contains(word))
    }

    /// What of its three texts answers `words`, which are in lower case: the
    /// ranges of each that hold a word, in the order typed and merged where
    /// they meet. Kept for nothing: it is asked for a row the screen paints.
    fn matches(&self, words: &[&str]) -> Matches {
        Matches::of(
            [
                Folded::of(&self.name),
                Folded::of(&self.about),
                Folded::of(&self.aside),
            ],
            words,
        )
    }
}

/// What a row answers of the query: for each text it draws, the byte ranges of
/// it that hold a word, in the order typed and merged where they meet. A text
/// the query does not touch has none.
#[derive(Debug, Default)]
struct Matches {
    name: Vec<Range<usize>>,
    about: Vec<Range<usize>>,
    aside: Vec<Range<usize>>,
}

impl Matches {
    /// The ranges of `folded`, one text of a row each, that hold a word of
    /// `words`.
    fn of(folded: [Folded; 3], words: &[&str]) -> Self {
        let [name, about, aside] = folded;

        Self {
            name: held(&name, words),
            about: held(&about, words),
            aside: held(&aside, words),
        }
    }
}

/// The ranges of `folded` that hold a word of `words`, merged where one meets
/// the next.
fn held(folded: &Folded, words: &[&str]) -> Vec<Range<usize>> {
    let ranges = (words.iter().copied())
        .flat_map(|word| folded.find(word))
        .collect();

    merged(ranges)
}

/// `ranges` in the order they were found, joined where one meets the next: a
/// word typed over another is one stretch of paint, never two.
fn merged(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_by_key(|range| (range.start, range.end));

    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }

    merged
}

/// A text in lower case, and where each of its characters stood in the text
/// it was read from: what a match of the folded text needs to paint the
/// original, whatever its case, and whatever characters case folding made of
/// it.
struct Folded {
    text: String,
    /// For each byte of `text`, the bytes of the text read that its character
    /// covers.
    at: Vec<Range<usize>>,
}

impl Folded {
    fn of(text: &str) -> Self {
        let mut at = Vec::with_capacity(text.len());

        // A character's own lower case says how much of the folded text it
        // takes. The whole text is folded whole all the same, since a
        // character's lower case may turn on the one beside it — a Greek sigma
        // is a final one at the end of a word — and the two agree in length.
        for (start, ch) in text.char_indices() {
            let held = start..start + ch.len_utf8();
            let to = at.len() + (ch.to_lowercase()).map(char::len_utf8).sum::<usize>();

            at.resize(to, held);
        }

        let lower = text.to_lowercase();
        debug_assert_eq!(at.len(), lower.len());

        Self { text: lower, at }
    }

    /// Where `word`, which is in lower case, stands in this text: the whole of
    /// each character it is found in, so that a word holding half of one
    /// paints all of it.
    fn find<'a>(&'a self, word: &'a str) -> impl Iterator<Item = Range<usize>> + 'a {
        (self.text.match_indices(word)).map(|(at, found)| {
            let first = self.at[at].start;
            let last = (self.at[at + found.len() - 1]).end;

            first..last
        })
    }
}

/// What a click on the menu lands on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    /// The chevron of an item that has children: it closes or opens.
    Fold,
    /// The item's own row: it is the choice.
    Item,
    /// Inside the query editor, at viewport-relative `(row, column)`.
    Query { row: usize, column: usize },
}

pub struct Menu<T> {
    title: String,
    query: Composer,
    items: Vec<Item<T>>,
    /// The items the query leaves, in the order shown, with what stands
    /// beneath a closed one left out while the list shows the tree.
    left: Vec<usize>,
    /// What the rows on the last screen answer of the query, by their place in
    /// `items`: worked out for the rows painted and no others, and forgotten
    /// with the query that asked. A search lists every line of a session, and
    /// a line no screen paints is never folded.
    answers: BTreeMap<usize, Matches>,
    /// The chosen one's place in `left`.
    at: usize,
    /// The first of `left` on screen.
    top: usize,
    /// The number of item rows on the last screen.
    shown: usize,
    /// The row the first painted item stands on. The list stands against
    /// the query under it, so the blank rows are above it.
    item_top: usize,
    /// The first query row on the last screen, and how many rows it took.
    query_top: usize,
    query_rows: usize,
    /// Those the person opened, by their place in `items`: a branch that
    /// holds anything is closed until it is opened.
    open: BTreeSet<usize>,
    /// The item the cursor is to open on, by its place in `items`, where the
    /// surface names one: the row a session has now. The foot otherwise.
    now: Option<usize>,
    /// Which way the list reads from the query under it.
    reading: Reading,
    /// What stands under the list of a surface that has something to say
    /// besides it: a question that waits on the person. It takes a row, and
    /// nothing else: the query and the list stay the person's.
    indicator: Option<Line>,
}

impl<T> Menu<T> {
    pub fn new(title: &str, items: Vec<Item<T>>) -> Self {
        let mut menu = Self {
            title: title.into(),
            query: Composer::single_line(),
            items,
            left: Vec::new(),
            answers: BTreeMap::new(),
            at: 0,
            top: 0,
            shown: 0,
            item_top: 0,
            query_top: 0,
            query_rows: 0,
            open: BTreeSet::new(),
            now: None,
            reading: Reading::Up,
            indicator: None,
        };

        menu.filter();
        menu
    }

    /// The item the cursor opens on, at `place` of `items`: the row the
    /// session has now, wherever the list stands it. One that stands at the
    /// foot otherwise. A list that does not hold it yet keeps the place for
    /// what fills it: the profile a session has is named before the owner has
    /// said what there is.
    pub fn opens_on(&mut self, place: usize) {
        self.now = Some(place);
        if let Some(at) = self.left.iter().position(|item| *item == place) {
            self.now = None;
            self.at = at;
        }
    }

    /// Opens the branches that `places` stand in, and lists what that
    /// leaves: the way to a row a surface names, where the rest stays
    /// closed. The row the cursor is on stays on it.
    pub fn opening(&mut self, places: &[usize]) -> bool {
        let opened: BTreeSet<usize> = (places.iter().copied())
            .filter(|place| self.has_children(*place))
            .collect();

        if opened.is_empty() {
            return false;
        }
        let chosen = self.left.get(self.at).copied();

        self.open.extend(opened);
        self.filter();
        self.at = chosen
            .and_then(|chosen| self.left.iter().position(|item| *item == chosen))
            .unwrap_or(self.at);
        true
    }

    /// Reads down from the top, away from the query: the way the chat reads,
    /// which a timeline keeps. Its first row stands at the top and the last
    /// against the query, each branch hanging under the row it grew from.
    pub fn reads(mut self, reading: Reading) -> Self {
        self.reading = reading;
        self.filter();
        self
    }

    /// Allow multiple lines in the query, for free-form text arguments.
    pub fn multiline(mut self) -> Self {
        self.query.set_multiline();
        self
    }

    /// The menu with `text` typed already.
    pub fn typed(mut self, text: &str) -> Self {
        // What does not fit a draft does not fit here: it stays empty.
        let _ = self.query.set(text.into());

        self.filter();
        self
    }

    /// The menu with nothing typed: all of it is listed again, as it was
    /// closed before, the cursor on the item it was on.
    pub fn clear(&mut self) {
        let was = self.left.get(self.at).copied();
        let _ = self.query.set(String::new());

        self.filter();
        self.at = (self.left.iter().position(|item| Some(*item) == was))
            .unwrap_or_else(|| self.against());
    }

    /// Empty the query as one undo step, from any caret, and list what
    /// that leaves: all of it, from the first.
    pub fn clear_query(&mut self) {
        self.query.clear();

        self.filter();
    }

    /// What the surface says besides the list, over the query and under
    /// whatever the person should read now.
    pub fn indicate(&mut self, line: Option<Line>) {
        self.indicator = line;
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    /// Calls the menu something else: what it lists has changed.
    pub fn retitle(&mut self, title: &str) {
        self.title = title.into();
    }

    /// What was typed.
    pub fn query(&self) -> &str {
        self.query.text()
    }

    /// Whether this menu has any items to select from.
    pub fn has_items(&self) -> bool {
        !self.items.is_empty()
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
    /// is still listed, and what was opened stays open where it is still a
    /// parent.
    pub fn relist(&mut self, items: Vec<Item<T>>, same: impl Fn(&T, &T) -> bool) {
        let old = std::mem::replace(&mut self.items, items);
        let was = self.left.get(self.at).map(|item| &old[*item].value);
        let empty = self.left.is_empty();
        let (at, top) = (self.at, self.top);

        let open: BTreeSet<usize> = (self.open.iter())
            .filter_map(|index| {
                let opened = &old.get(*index)?.value;
                let at = (self.items.iter()).position(|item| same(&item.value, opened))?;

                self.has_children(at).then_some(at)
            })
            .collect();

        self.open = open;
        self.filter();

        let kept = was.and_then(|was| {
            let mut left = self.left.iter();
            left.position(|item| same(&self.items[*item].value, was))
        });
        // A list that was empty until now opens where its surface said, or at
        // its foot; one that held the item it was on stays on it.
        let named = self
            .now
            .take()
            .and_then(|place| self.left.iter().position(|item| *item == place));
        self.at = match kept {
            Some(kept) => kept,
            None if empty => named.unwrap_or_else(|| self.against()),
            None => at.min(self.left.len().saturating_sub(1)),
        };
        self.top = top;
    }

    /// Opens or closes what the cursor is on, where it has something
    /// beneath it: what stands there shows or not. Says whether it did.
    /// Nothing else moves: the list stays, the row chosen with it.
    pub fn fold(&mut self) -> bool {
        let Some(index) = self.left.get(self.at).copied() else {
            return false;
        };
        if !self.whole() || !self.has_children(index) {
            return false;
        }

        self.toggle(index);
        true
    }

    /// Left or right in a list that is a tree: out of the row's branch, or
    /// in under the row. Says whether the tree took the key: a list that is
    /// flat, and one a query has narrowed, leaves the key to the caret.
    ///
    /// Out of a branch open over what it holds closes it; out of a closed
    /// branch, or of a row with nothing beneath it, goes to the branch the
    /// row stands under. In under a closed branch opens it; in under an
    /// open one goes to its first row; and in at a row with nothing beneath
    /// it goes on to the row after everything its branch holds. Either way
    /// the row a branch closes keeps the cursor, as a chevron's does.
    pub fn browse(&mut self, way: Way) -> bool {
        if !self.tree() {
            return false;
        }
        let Some(index) = self.left.get(self.at).copied() else {
            return false;
        };

        let branch = self.has_children(index);
        let closed = branch && !self.open.contains(&index);
        let to = match way {
            Way::Back if branch && !closed => {
                self.toggle(index);
                return true;
            }
            Way::On if closed => {
                self.toggle(index);
                return true;
            }
            Way::On if branch => self.child(self.at),
            Way::Back => self.parent(self.at),
            // The branch a row with nothing beneath it stands in, whose
            // subtree is what the key goes past.
            Way::On => self.past(self.parent(self.at).unwrap_or(self.at)),
        };

        if let Some(place) = to {
            self.at = place;
        }
        true
    }

    /// Moves the cursor by one, and stops at either end.
    pub fn step(&mut self, way: Way) {
        self.advance(way, 1);
    }

    /// Moves by as many results as the last page showed.
    pub fn page(&mut self, way: Way) {
        self.advance(way, self.shown.max(1));
    }

    fn advance(&mut self, way: Way, rows: usize) {
        self.at = match way {
            Way::Back => self.at.saturating_sub(rows),
            Way::On => self
                .at
                .saturating_add(rows)
                .min(self.left.len().saturating_sub(1)),
        };
    }

    /// Moves the cursor to a painted item. Query, notice and blank rows
    /// are not choices; only a painted chevron can fold an item.
    pub fn hit(&mut self, row: usize, column: usize, width: usize) -> Option<Hit> {
        if row < self.item_top || row >= self.item_top + self.shown {
            return None;
        }
        let at = self.top + row - self.item_top;
        let index = *self.left.get(at)?;
        self.at = at;

        let gutter = self.gutter(index, width, self.tree());
        let on_chevron =
            gutter >= 2 && self.has_children(index) && (gutter - 2..gutter).contains(&column);

        Some(if on_chevron { Hit::Fold } else { Hit::Item })
    }

    /// Classifies a pointer press across the whole menu surface, including
    /// the query editor rows below the border.
    pub fn press(&mut self, row: usize, column: usize, width: usize) -> Option<Hit> {
        if row >= self.query_top && row < self.query_top + self.query_rows {
            return Some(Hit::Query {
                row: row - self.query_top,
                column,
            });
        }

        self.hit(row, column, width)
    }

    /// Moves the query caret to viewport-relative `(row, column)` of the last
    /// screen.
    pub fn click_query(&mut self, row: usize, column: usize) {
        self.query.click(row, column);
    }

    /// Scrolls a multiline query with the wheel when the pointer is over it
    /// and it overflows its viewport.
    pub fn wheel(&mut self, row: usize, down: bool, rows: usize) -> bool {
        if row >= self.query_top && row < self.query_top + self.query_rows {
            return self.query.wheel(down, rows);
        }

        false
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

    /// Whether the list shows the tree: nothing is typed, so everything is
    /// listed and what has children is closed or opened in place.
    fn whole(&self) -> bool {
        self.query.text().trim().is_empty()
    }

    /// Whether the list is a tree at all: nothing is typed, and something
    /// stands beneath a root. Only then do the arrows move about the tree,
    /// and only then has a row a chevron.
    fn tree(&self) -> bool {
        self.whole() && (self.items.iter()).any(|item| item.depth > 0)
    }

    /// The place of the row the one at `at` stands under: the nearest
    /// before it that stands less deep.
    fn parent(&self, at: usize) -> Option<usize> {
        let depth = self.items[self.left[at]].depth;

        (self.left[..at].iter()).rposition(|index| self.items[*index].depth < depth)
    }

    /// The place of the first row under the branch at `at`, while it is
    /// open over them.
    fn child(&self, at: usize) -> Option<usize> {
        let next = at + 1;
        let depth = self.items[self.left[at]].depth;
        let beneath = (self.left.get(next)).is_some_and(|index| self.items[*index].depth > depth);

        beneath.then_some(next)
    }

    /// The place of the row after everything the branch at `at` holds.
    fn past(&self, at: usize) -> Option<usize> {
        let depth = self.items[self.left[at]].depth;
        let after = at + 1..self.left.len();

        after
            .into_iter()
            .find(|place| self.items[self.left[*place]].depth <= depth)
    }

    /// Opens the branch at `index` over what it holds, or closes it again.
    /// The list stays, the row chosen with it.
    fn toggle(&mut self, index: usize) {
        if !self.open.remove(&index) {
            self.open.insert(index);
        }
        let top = self.top;

        self.filter();
        self.at = (self.left.iter().position(|item| *item == index)).unwrap_or(0);
        self.top = top.min(self.at);
    }

    /// Works out what the rows `drawn` of `left` answer of the query, for the
    /// ones that have not answered it yet, and forgets the answers of the rows
    /// no longer painted: one screenful is held, however long the list. A word
    /// a row was kept by is always one its texts hold, so what is asked for
    /// here is a paint, never a decision.
    fn gather(&mut self, drawn: Range<usize>) {
        let query = self.query.text().to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();

        if words.is_empty() {
            self.answers.clear();
            return;
        }

        let painted: Vec<usize> = self.left[drawn].to_vec();

        self.answers.retain(|place, _| painted.contains(place));
        for place in painted {
            if self.answers.contains_key(&place) {
                continue;
            }
            let matches = self.items[place].matches(&words);

            self.answers.insert(place, matches);
        }
    }

    /// Whether the item at `index` has children: the item right after it
    /// stands deeper than it does.
    fn has_children(&self, index: usize) -> bool {
        let depth = self.items[index].depth;

        (self.items.get(index + 1)).is_some_and(|next| next.depth > depth)
    }

    fn gutter(&self, index: usize, width: usize, tree: bool) -> usize {
        if !tree || width < 3 {
            return 0;
        }

        (self.items[index].depth.saturating_add(1).saturating_mul(2)).min(width - 1)
    }

    fn mark(&self, index: usize, gutter: usize) -> String {
        if gutter == 0 {
            return String::new();
        }
        let glyph = match self.has_children(index) {
            false => Glyph::Blank,
            true if !self.open.contains(&index) => Glyph::Closed,
            true => Glyph::Open,
        };

        format!("{}{}", " ".repeat(gutter - 2), glyph.mark())
    }

    /// An item is left when it holds every word typed, whatever the case.
    /// Those whose name begins with the first word stand last, against the
    /// query; the order is otherwise the one given, above them. Nothing
    /// typed lists the tree as it stands, every branch closed. Either way the
    /// cursor opens on the row against the query, unless the surface named
    /// the item it opens on.
    fn filter(&mut self) {
        let query = self.query.text().to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        let first = words.first().copied().unwrap_or_default();

        let (mut begins, mut holds) = (Vec::new(), Vec::new());
        // Nothing typed paints no match, and a row a screen does not paint is
        // never folded: what each one answers is worked out for the rows the
        // screen that shows it paints.
        self.answers.clear();

        for (index, item) in self.items.iter().enumerate() {
            if !item.holds(&words) {
                continue;
            }
            match item.name.to_lowercase().starts_with(first) {
                true => begins.push(index),
                false => holds.push(index),
            }
        }

        begins.extend(holds);
        self.left = self.shown(self.rising(begins));
        self.at = self
            .now
            .take()
            .and_then(|place| self.left.iter().position(|item| *item == place))
            .unwrap_or_else(|| self.against());
        self.top = 0;
        self.shown = 0;
    }

    /// `listed` as the list is read: up from the query, so that what stands
    /// first stands last, against it; or down from the top, as it came. A
    /// list that is no tree turns over whole. A tree turns over its branches
    /// alone, each keeping its own rows, what it holds right under it.
    fn rising(&self, listed: Vec<usize>) -> Vec<usize> {
        if self.reading == Reading::Down {
            return listed;
        }

        if !self.tree() {
            return listed.into_iter().rev().collect();
        }

        let mut branches: Vec<&[usize]> = listed
            .chunk_by(|_, index| self.items[*index].depth > 0)
            .collect();
        branches.reverse();

        branches.concat()
    }

    /// The place of the row against the query, where the cursor opens: the
    /// foot of a list that is no tree; of a tree, the row its first branch
    /// begins with, which stands there over what the branch holds. A list
    /// that reads down has no branch at its foot: the last row it lists is
    /// the one that stands against the query.
    fn against(&self) -> usize {
        let foot = self.left.len().saturating_sub(1);

        if !self.tree() || self.reading == Reading::Down {
            return foot;
        }

        (self.left.iter())
            .rposition(|index| self.items[*index].depth == 0)
            .unwrap_or(foot)
    }

    /// `listed` with what stands beneath a closed item left out, while the
    /// list shows the tree. A query that is typed leaves all of it.
    fn shown(&self, listed: Vec<usize>) -> Vec<usize> {
        if !self.whole() {
            return listed;
        }

        let mut shown = Vec::with_capacity(listed.len());
        // How deep the closed item is whose children are being left out.
        let mut closed: Option<usize> = None;

        for index in listed {
            let depth = self.items[index].depth;

            if let Some(above) = closed {
                if depth > above {
                    continue;
                }
                closed = None;
            }
            if self.has_children(index) && !self.open.contains(&index) {
                closed = Some(depth);
            }
            shown.push(index);
        }

        shown
    }

    /// The whole screen: what the query leaves at the top of it, then the
    /// notice, the border of the query and the query. With them, where the
    /// caret is: row and column, from 0. Too few rows for the border and the
    /// query both, the border is what gives way: the person types into the
    /// query, and it stays in sight.
    pub fn screen(
        &mut self,
        width: u16,
        height: u16,
        notice: Option<Line>,
    ) -> (Vec<Line>, Option<(u16, u16)>) {
        let mut badge = Line::new(Style::Chrome, "─ ");
        badge
            .spans
            .extend(Line::new(Style::Muted, &format!("{} ", self.title)).spans);
        let aside = if self.items.is_empty() {
            Line::default()
        } else {
            let text = match self.left.len() {
                0 => format!("0/{}", self.items.len()),
                shown => format!("{}/{shown}", self.at + 1),
            };
            let count =
                Line::new(Style::Muted, &format!(" {text} ")).and(Style::Chrome, "─".into());

            if columns(&count.text()) < usize::from(width) {
                count
            } else {
                Line::default()
            }
        };
        let typed = composer_paint::bottom(&mut self.query, width, height, &badge, &aside, None);

        let (width, height) = (usize::from(width), usize::from(height));

        let start = height - typed.lines.len();
        let has_border = usize::from(typed.lines.len() > 1);
        self.query_top = start + has_border;
        self.query_rows = typed.lines.len().saturating_sub(has_border);

        // What the person should read comes first, then what the surface
        // says besides the list: each takes a row where there is one, and
        // neither is a row of the list.
        let mut room = start;
        let notice = notice.filter(|_| room > 0);
        room = room.saturating_sub(usize::from(notice.is_some()));

        let indicator = self.indicator.clone().filter(|_| room > 0);
        room = room.saturating_sub(usize::from(indicator.is_some()));

        // The cursor stays in sight.
        self.top = self.top.min(self.at);
        if room > 0 && self.at >= self.top + room {
            self.top = self.at + 1 - room;
        }

        // A room grown again leaves no blanks above a list that stands near
        // its end: its last rows fill the room, and the cursor is among
        // them, for it stands at or under their first.
        if room > 0 {
            let last = self.left.len().saturating_sub(room);
            if self.at >= last && self.top > last {
                self.top = last;
            }
        }

        // The column what an item is begins in, after its name and what
        // stands before it. A name wider than that column is no row's to
        // widen: it says its own about after itself, and the rows under it
        // keep the column they share.
        let tree = self.tree();
        let names = self
            .left
            .iter()
            .copied()
            .filter(|index| !self.items[*index].about.is_empty())
            .map(|index| self.gutter(index, width, tree) + columns(&self.items[index].name))
            .filter(|begins| *begins <= NAMES)
            .max();
        let names = names.unwrap_or(NAMES).min(width / 3);

        self.shown = self.left.len().saturating_sub(self.top).min(room);
        // The list stands against the query under it: the blanks are above.
        self.item_top = room - self.shown;

        // What the rows this screen paints answer of the query: the ones it
        // paints again keep what they answered, and no row it leaves out is
        // folded at all.
        let last = (self.top + self.shown).min(self.left.len());
        self.gather(self.top.min(last)..last);

        let mut lines = Vec::with_capacity(height);
        lines.resize_with(self.item_top, Line::default);
        let shown = self.left.iter().enumerate().skip(self.top).take(room);
        // What nothing answers, for the rows of a list with nothing to answer:
        // every row while nothing is typed.
        let none = Matches::default();

        lines.extend(shown.map(|(at, index)| {
            let item = &self.items[*index];
            let gutter = self.gutter(*index, width, tree);
            let mark = self.mark(*index, gutter);
            let matches = self.answers.get(index).unwrap_or(&none);

            row(item, matches, &mark, at == self.at, names, width)
        }));
        lines.extend(indicator);
        lines.extend(notice);
        lines.extend(typed.lines);

        let start = u16::try_from(start).unwrap_or(u16::MAX);
        let cursor = typed.cursor.map(|(row, column)| (start + row, column));

        (lines, cursor)
    }
}

/// The name, what it is, and at the right edge its aside, each painted with
/// what of it answers the query. The aside gives way if too little of the
/// description would remain. The chosen item's selection spans the whole
/// width, and the match keeps showing on it.
fn row<T>(
    item: &Item<T>,
    matches: &Matches,
    mark: &str,
    chosen: bool,
    names: usize,
    width: usize,
) -> Line {
    let style = |style| if chosen { Style::Selection } else { style };

    // A name is one line, whatever it was taken from.
    let name = item.name.lines().next().unwrap_or_default();
    let mut line = painted(
        Line::new(style(Style::Muted), mark).on(chosen.then_some(Style::Selection)),
        name,
        &matches.name,
        style(Style::Text),
    );

    // The column the about begins in.
    let mut begins = columns(&line.text());

    if !item.about.is_empty() {
        let gap = names.saturating_sub(begins) + 2;

        begins += gap;
        line = line.and(style(Style::Muted), " ".repeat(gap));
        line = painted(line, &item.about, &matches.about, style(Style::Muted));
    }

    // What the aside takes at the right edge, escaped as it is drawn.
    let (taken, wanted) = (columns(&line.text()), columns(&safe(&item.aside)));

    // What the line has for the name and the about, beside the aside.
    let beside = width.saturating_sub(wanted + 2);
    let stays = wanted > 0 && (taken <= beside || beside >= begins + ABOUT);

    if !stays {
        return cut(line, width, style(Style::Muted));
    }

    line = cut(line, beside, style(Style::Muted));

    let gap = " ".repeat(width - columns(&line.text()) - wanted);
    line = line.and(style(Style::Muted), gap);
    painted(line, &item.aside, &matches.aside, style(Style::Muted))
}

/// `line` with `text` after it at `style`, the ranges of `text` that answer
/// the query in the match style: each of them, and what stands between them.
/// A range past the text drawn paints nothing: a name is its first line,
/// while the query searches all of it.
fn painted(mut line: Line, text: &str, matched: &[Range<usize>], style: Style) -> Line {
    let mut at = 0;

    for range in matched {
        let (start, end) = (
            range.start.max(at).min(text.len()),
            range.end.min(text.len()),
        );

        if at < start {
            line = line.and(style, safe(&text[at..start]));
        }
        if start < end {
            line = line.and(Style::Match, safe(&text[start..end]));
        }

        at = at.max(end);
    }

    if at < text.len() {
        line = line.and(style, safe(&text[at..]));
    }

    line
}

/// The line in `width` columns: what does not fit ends in a mark of `style`.
fn cut(line: Line, width: usize, style: Style) -> Line {
    if width == 0 {
        return line.clip(0);
    }
    if columns(&line.text()) <= width {
        return line;
    }

    line.clip(width.saturating_sub(1)).and(style, "…".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_front::keys::Code;

    /// A text folded is the lower case of it, character for character: what
    /// the matcher reads is what the one string it used to read was.
    #[test]
    fn a_text_folded_is_the_lower_case_of_it() {
        for text in [
            "model settings",
            "İstanbul",
            "ΑΣ ΣΟΦΟΣ",
            "ǅungla",
            "ẞ",
            "Ō模型",
        ] {
            assert_eq!(Folded::of(text).text, text.to_lowercase(), "{text}");
        }
    }

    /// An item is kept exactly as the three of its texts read as one string
    /// kept it: the ranges say what of it answered, never whether it did.
    #[test]
    fn an_item_is_kept_exactly_as_its_three_texts_as_one_were() {
        let items = [
            ("model settings", "the effort", "ctrl+m"),
            ("İstanbul", "", ""),
            ("模型", "a b", ""),
            ("ΑΣ", "", ""),
            ("", "", "ctrl+c"),
        ];
        let queries = [
            "mo se", "MO", "i", "İ", "型", "effort", "m", "zz", "", "ctrl", "b a", "ς", "σ",
        ];

        for (name, about, aside) in items {
            let item = Item {
                name: name.into(),
                about: about.into(),
                aside: aside.into(),
                depth: 0,
                value: (),
            };
            let text = format!("{name} {about} {aside}").to_lowercase();

            for query in queries {
                let lower = query.to_lowercase();
                let words: Vec<&str> = lower.split_whitespace().collect();
                let held = words.iter().all(|word| text.contains(word));

                assert_eq!(item.holds(&words), held, "{name} / {query}");
            }
        }
    }

    /// Nothing typed folds nothing, and a row no screen paints is never
    /// folded: a search lists every line of a session, and only the rows of
    /// the screen are asked what of them to paint.
    #[test]
    fn only_the_rows_a_screen_paints_are_folded() {
        let items = || {
            let item = |name: String| Item {
                name,
                about: String::new(),
                aside: String::new(),
                depth: 0,
                value: (),
            };

            (0..40).map(|at| item(format!("line {at}"))).collect()
        };
        let shows = |menu: &mut Menu<()>| {
            let (lines, _) = menu.screen(40, 10, None);

            (lines.iter()).any(|line| (line.spans.iter()).any(|span| span.style == Style::Match))
        };

        // Nothing typed: the list is all forty rows, none of them is folded,
        // and none of them answers anything.
        let mut plain = Menu::new("search", items());
        assert!(plain.answers.is_empty(), "nothing typed folds nothing");
        assert!(!shows(&mut plain));
        assert!(plain.answers.is_empty());

        // Typed: the filter folds nothing, and every row holds the word. The
        // screen asks, and the rows it paints are the only ones folded.
        let mut menu = Menu::new("search", items()).typed("line");
        assert!(menu.answers.is_empty(), "a filter keeps, a screen paints");
        assert!(shows(&mut menu));
        assert!(menu.shown > 0 && menu.shown < 40);
        assert_eq!(menu.answers.len(), menu.shown, "one screenful, no more");

        // Scrolled, the rows it paints now are folded, and the ones it left
        // behind are forgotten: one screenful, however long the list.
        for _ in 0..10 {
            menu.step(Way::Back);
        }
        assert!(shows(&mut menu));
        assert_eq!(menu.answers.len(), menu.shown);
    }

    #[test]
    fn clicking_single_line_and_multiline_menu_queries_moves_the_caret() {
        let mut single = Menu::new("name", Vec::<Item<()>>::new()).typed("hello");
        let (_, caret) = single.screen(40, 10, None);
        assert_eq!(caret, Some((9, 5)));

        assert_eq!(
            single.press(9, 2, 40),
            Some(Hit::Query { row: 0, column: 2 })
        );
        single.click_query(0, 2);
        single.key(Key::new(Code::Char('X')));
        assert_eq!(single.query(), "heXllo");

        let mut multi = Menu::new("explain", Vec::<Item<()>>::new())
            .multiline()
            .typed("first\nsecond");
        let (_, caret) = multi.screen(40, 10, None);
        assert_eq!(caret, Some((9, 6)));

        // Row 8 is the first line of the two-line query; row 9 is the second.
        assert_eq!(
            multi.press(8, 3, 40),
            Some(Hit::Query { row: 0, column: 3 })
        );
        multi.click_query(0, 3);
        multi.key(Key::new(Code::Char('!')));
        assert_eq!(multi.query(), "fir!st\nsecond");
    }

    #[test]
    fn wheel_over_multiline_query_scrolls_only_when_query_overflows() {
        let item = |name: &str, value| Item {
            name: name.into(),
            about: String::new(),
            aside: String::new(),
            depth: 0,
            value,
        };
        let items = || vec![item("alpha", 1), item("beta", 2)];

        // Short query fits without scrolling -> wheel returns false so caller steps list.
        let mut short = Menu::new("explain", items()).multiline().typed("one\ntwo");
        let _ = short.screen(40, 12, None);
        assert!(!short.wheel(11, false, 1));

        // Long overflowing multiline query -> wheel over the query region returns true.
        let long_text = (1..=12)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut long = Menu::new("explain", items()).multiline().typed(&long_text);
        let (lines, _) = long.screen(40, 12, None);
        let bottom_row = lines.len() - 1;
        assert!(long.wheel(bottom_row, false, 2));
        // Wheel above the query region returns false so the list scrolls instead.
        assert!(!long.wheel(0, false, 2));
    }

    #[test]
    fn the_list_stands_against_the_query_with_the_blanks_above_it() {
        let item = |name: &str, value| Item {
            name: name.into(),
            about: String::new(),
            aside: String::new(),
            depth: 0,
            value,
        };
        let items = vec![item("alpha", 1), item("beta", 2)];
        let mut menu = Menu::new("pick", items);

        // Ten rows: the query takes its border and its row, the last two,
        // and the items stand against them, not from the top of the screen.
        // The first of them is the one against the query, the rest above it.
        let (lines, _) = menu.screen(40, 10, None);
        assert_eq!(lines.len(), 10);
        assert!(lines[..6].iter().all(|line| line.text().is_empty()));
        assert!(lines[6].text().starts_with("beta"));
        assert!(lines[7].text().starts_with("alpha"));

        // A press lands on what is painted: the blanks above are no choice.
        assert!(menu.hit(0, 0, 40).is_none());
        assert!(menu.hit(5, 0, 40).is_none());
        assert_eq!(menu.hit(6, 0, 40), Some(Hit::Item));
        assert_eq!(menu.chosen(), Some(&2));
        assert_eq!(menu.hit(7, 3, 40), Some(Hit::Item));
        assert_eq!(menu.chosen(), Some(&1));
        assert!(menu.hit(8, 0, 40).is_none());
    }

    #[test]
    fn a_query_lists_its_matches_turned_around_with_the_best_against_it() {
        let item = |name: &str, value| Item {
            name: name.into(),
            about: String::new(),
            aside: String::new(),
            depth: 0,
            value,
        };
        let items = || vec![item("alpha", 1), item("azure", 2), item("beta", 3)];

        // Nothing typed: the first of the list stands against the query and
        // is chosen, the rest climb away above it.
        let mut plain = Menu::new("pick", items());
        let (lines, _) = plain.screen(40, 10, None);
        assert_eq!(plain.chosen(), Some(&1));
        assert!(lines[5].text().starts_with("beta"));
        assert!(lines[7].text().starts_with("alpha"));
        assert!(lines[8].text().starts_with('─'));

        // Typed: the best of the matches stands at the foot of them against
        // the query, and the cursor on it. `alpha` and `azure` begin with
        // `a`; `beta` only holds it.
        let mut menu = Menu::new("pick", items()).typed("a");
        let (lines, _) = menu.screen(40, 10, None);
        assert_eq!(menu.chosen(), Some(&1));
        assert!(lines[5].text().starts_with("beta"));
        assert!(lines[6].text().starts_with("azure"));
        assert!(lines[7].text().starts_with("alpha"));
        assert!(lines[8].text().starts_with('─'));

        // More matches than rows: the best still stands against the query,
        // and the weaker ones stand above it.
        let many = vec![
            item("alpha", 1),
            item("azure", 2),
            item("atom", 3),
            item("area", 4),
        ];
        let mut wide = Menu::new("pick", many).typed("a");
        let (lines, _) = wide.screen(40, 4, None);
        assert_eq!(wide.chosen(), Some(&1));
        assert!(lines[0].text().starts_with("azure"));
        assert!(lines[1].text().starts_with("alpha"));
    }
}
