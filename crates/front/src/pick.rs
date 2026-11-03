//! A list to pick from under the prompt. The word being typed filters it;
//! the arrows move through it. Plain state: the caller acts on the pick.
use crate::{
    line::{Line, Style, clip, safe},
    width::columns,
};
use lh_core::command::{Aliases, entries};
use std::collections::BTreeSet;

/// Rows shown at most, the count above them aside.
pub const ROWS: usize = 8;
/// The mark of a session that is running: the spinner's first frame, held,
/// so a list reads as still.
const RUNNING: char = '\u{2884}';
/// The mark of a session that finished and was not shown since.
const DONE: char = '\u{2713}';
/// Columns before a label: the marker and the current flag.
const MARKERS: usize = 4;
/// Columns between a label and its description.
const GAP: usize = 2;
/// Columns a description keeps when labels are aligned, else they wrap to
/// the unaligned layout.
const DETAIL_MIN: usize = 20;
/// The owner admits up to 8192 rewind labels, separately charged modal data.
/// A portable picker must preserve every label in that valid bounded reply.
pub const ITEM_LIMIT: usize = 8192;

/// Native host facts and portable lists share one value schema.
pub type Item = lh_core::command::Choice;

/// What a pick does with its value once it is in the prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A `/` command name: Enter runs it, Tab leaves it to finish.
    Command,
    /// A `/` command's argument, which may hold spaces.
    Argument,
    /// A `$` snippet name: Enter expands it.
    Snippet,
    /// Every command over the draft: Enter runs the chosen command, never
    /// submits the draft as model work; Tab fills the command in.
    Palette,
}

pub struct Pick {
    pub kind: Kind,
    /// Where the word starts in the prompt, and the text before it: when
    /// that changes, the list closes.
    pub start: usize,
    pub head: String,
    items: Vec<Item>,
    word: String,
    /// The chosen row, an index into the matches.
    selected: usize,
    /// The items whose children show, by value: a child folds under its
    /// parent until the arrows open it.
    open: BTreeSet<String>,
    /// Some item has a depth: rows draw the tree.
    tree: bool,
}
impl Pick {
    pub fn new(kind: Kind, head: &str, mut items: Vec<Item>, word: &str) -> Self {
        items.truncate(ITEM_LIMIT);
        let tree = items.iter().any(|item| item.depth > 0);
        let mut pick = Self {
            kind,
            start: head.len(),
            head: head.into(),
            items,
            word: word.into(),
            selected: 0,
            open: BTreeSet::new(),
            tree,
        };
        // The current item is never folded away.
        let mut at = pick.items.iter().position(|item| item.current);
        while let Some(parent) = at.and_then(|index| pick.parent(index)) {
            pick.open.insert(pick.items[parent].value.clone());
            at = Some(parent);
        }
        pick.selected = pick.first();
        pick
    }
    /// The item `index` stands under, the nearest shallower one before it.
    fn parent(&self, index: usize) -> Option<usize> {
        let depth = self.items.get(index)?.depth;
        (0..index).rev().find(|&at| self.items[at].depth < depth)
    }
    fn parents(&self, index: usize) -> bool {
        (self.items.get(index + 1)).is_some_and(|next| next.depth > self.items[index].depth)
    }
    /// What `list.fold` or `list.unfold` does to the choice: the item whose
    /// children it hides or shows. Folding a child folds its parent. A
    /// filtered list is flat and folds nothing.
    fn folding(&self, open: bool) -> Option<usize> {
        if !self.word.is_empty() {
            return None;
        }
        let index = *self.matches().get(self.selected)?;
        let shown = self.open.contains(&self.items[index].value);
        match (open, self.parents(index), shown) {
            (true, true, false) | (false, true, true) => Some(index),
            (false, _, _) => self.parent(index),
            (true, _, _) => None,
        }
    }
    pub fn can_fold(&self, open: bool) -> bool {
        self.folding(open).is_some()
    }
    /// Hide or show the choice's children, keeping the choice on the item
    /// that folded.
    pub fn fold(&mut self, open: bool) {
        let Some(index) = self.folding(open) else {
            return;
        };
        let value = self.items[index].value.clone();
        match open {
            true => self.open.insert(value),
            false => self.open.remove(&value),
        };
        let matches = self.matches();
        self.selected = matches.iter().position(|&at| at == index).unwrap_or(0);
    }
    /// The label a row shows: under a tree, indented by depth, and a parent
    /// marked with the arrow that says whether its children show.
    fn label(&self, index: usize) -> String {
        let item = &self.items[index];
        if !self.tree {
            return safe(&item.label);
        }
        let mark = match self.parents(index) && self.word.is_empty() {
            false => "  ",
            true if self.open.contains(&item.value) => "▾ ",
            true => "▸ ",
        };
        format!("{}{mark}{}", "  ".repeat(item.depth), safe(&item.label))
    }
    /// The current item with no filter, else the best match.
    fn first(&self) -> usize {
        let matches = self.matches();
        (self.word.is_empty())
            .then(|| matches.iter().position(|&i| self.items[i].current))
            .flatten()
            .unwrap_or(0)
    }
    /// Items whose label or detail holds the word, ignoring case: labels
    /// that start with it first, else in their own order.
    pub fn matches(&self) -> Vec<usize> {
        if self.word.is_empty() {
            // Unfiltered, a folded item's children are hidden.
            let mut folded: Option<usize> = None;
            return (0..self.items.len())
                .filter(|&index| {
                    let depth = self.items[index].depth;
                    if folded.is_some_and(|at| depth > at) {
                        return false;
                    }
                    folded = (self.parents(index) && !self.open.contains(&self.items[index].value))
                        .then_some(depth);
                    true
                })
                .collect();
        }
        let word = self.word.to_lowercase();
        let mut found: Vec<(bool, usize)> = (self.items.iter().enumerate())
            .filter_map(|(index, item)| {
                let label = item.label.to_lowercase();
                let holds = label.contains(&word) || item.detail.to_lowercase().contains(&word);
                holds.then_some((!label.starts_with(&word), index))
            })
            .collect();
        found.sort_by_key(|&(later, _)| later);
        found.into_iter().map(|(_, index)| index).collect()
    }
    /// A new word: the choice starts over when it changed.
    pub fn filter(&mut self, word: &str) {
        if word != self.word {
            self.word = word.into();
            self.selected = self.first();
        }
    }
    /// Move the choice one row, wrapping at either end.
    pub fn step(&mut self, down: bool) {
        let last = self.matches().len().saturating_sub(1);
        self.selected = match down {
            true if self.selected >= last => 0,
            true => self.selected + 1,
            false if self.selected == 0 => last,
            false => self.selected - 1,
        };
    }
    /// Discovery lists omit commands this host cannot run, not disabled rows.
    pub(crate) fn restrict(&mut self, capabilities: crate::router::Capabilities) {
        if !matches!(self.kind, Kind::Command | Kind::Palette) {
            return;
        }
        let selected = self.chosen().map(|item| item.value.clone());
        self.items
            .retain(|item| capabilities.command(item.value.trim_start_matches('/')));
        self.selected = selected
            .and_then(|value| {
                self.matches()
                    .iter()
                    .position(|&i| self.items[i].value == value)
            })
            .unwrap_or(0);
    }
    /// Choose the match at `index` in `matches`, as clicking its row does.
    pub fn choose(&mut self, index: usize) {
        if index < self.matches().len() {
            self.selected = index;
        }
    }
    /// The match a click on item row `row` of `rows(width, height)` chooses:
    /// the count row that closes the list is no item.
    pub fn at(&self, row: usize, height: usize) -> Option<usize> {
        let shown = height.saturating_sub(1).clamp(1, ROWS);
        let top = self.selected.saturating_sub(shown - 1);
        let index = top + row;
        (row < shown && index < self.matches().len()).then_some(index)
    }
    pub fn chosen(&self) -> Option<&Item> {
        let index = *self.matches().get(self.selected)?;
        self.items.get(index)
    }
    /// What this list is, for a page's own picker: the matches, which of them
    /// is chosen, and where the visible window starts. `selected` is the
    /// absolute index an `Act::Pick` would name against `first`.
    pub fn state(&self, revision: u64) -> PickView {
        let matches = self.matches();
        let shown = ROWS.min(matches.len().max(1));
        let first = self.selected.saturating_sub(shown - 1);
        PickView {
            kind: self.kind,
            head: self.head.clone(),
            word: self.word.clone(),
            first,
            matches: matches.len(),
            selected: self.selected,
            revision,
            count: format!("{}/{}", matches.len(), self.items.len()),
            items: matches
                .iter()
                .skip(first)
                .take(shown)
                .map(|&index| Item {
                    label: self.label(index),
                    ..self.items[index].clone()
                })
                .collect(),
        }
    }
    /// At most `height - 1` rows around the choice, each clipped to `width`,
    /// and the count after them: the list ends with what it is. When the
    /// widest label and a useful part of the description fit, the
    /// descriptions start in one column.
    pub fn rows(&self, width: usize, height: usize) -> Vec<Line> {
        let matches = self.matches();
        let shown = height.saturating_sub(1).clamp(1, ROWS);
        let top = self.selected.saturating_sub(shown - 1);
        let count = format!("{}/{}", matches.len(), self.items.len());
        let labels = matches
            .iter()
            .map(|&index| columns(&self.label(index)))
            .max()
            .unwrap_or(0);
        let aligned = MARKERS + labels + GAP + DETAIL_MIN <= width;
        let mut rows = Vec::new();
        for (row, &index) in matches.iter().enumerate().skip(top).take(shown) {
            let item = &self.items[index];
            let chosen = row == self.selected;
            let (marker, style) = match chosen {
                true => ("› ", Style::Plain),
                false => ("  ", Style::Secondary),
            };
            // The flag column: the current mark, else the spinner of a
            // session that is running, else the tick of one that finished
            // and was not shown since.
            let current = match (item.current, item.running, item.done) {
                (true, _, _) => Line::raw(Style::Secondary, "* ".into()),
                (false, true, _) => Line::raw(Style::Accent, format!("{RUNNING} ")),
                (false, false, true) => Line::raw(Style::Accent, format!("{DONE} ")),
                (false, false, false) => Line::raw(Style::Secondary, "  ".into()),
            };
            let label = self.label(index);
            let pad = match aligned && !item.detail.is_empty() {
                true => labels - columns(&label),
                false => 0,
            };
            let mut line = Line::raw(Style::Accent, marker.into());
            line.0.extend(current.0);
            line = line.and(style, label + &" ".repeat(pad));
            if !item.detail.is_empty() {
                let room = width.saturating_sub(columns(&line.text()) + GAP);
                let detail = clip(&safe(&item.detail), room);
                line = line.and(Style::Secondary, format!("{}{detail}", " ".repeat(GAP)));
            }
            rows.push(line.clip(width));
        }
        // The count closes the list: the rows under the prompt read down to
        // the number of items the word leaves.
        rows.push(Line::new(Style::Secondary, &count));
        rows
    }
}

/// One canonical discovery row; aliases are searchable beside their command.
pub fn commands(aliases: &Aliases) -> Vec<Item> {
    entries()
        .map(|(name, usage, what)| {
            let names: Vec<_> = aliases
                .rows()
                .filter(|(_, target, _)| *target == name)
                .map(|(alias, _, _)| alias)
                .collect();
            Item {
                value: name.into(),
                label: usage.into(),
                detail: if names.is_empty() {
                    what.into()
                } else {
                    format!("{what} · aliases: {}", names.join(", "))
                },
                ..Item::default()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(label: &str, detail: &str, current: bool) -> Item {
        Item {
            value: label.into(),
            label: label.into(),
            detail: detail.into(),
            current,
            ..Item::default()
        }
    }
    fn list() -> Vec<Item> {
        vec![
            item("fast", "gpt-5-mini", false),
            item("local", "qwen · fast enough", true),
            item("fable", "claude", false),
        ]
    }
    fn texts(pick: &Pick) -> Vec<String> {
        pick.rows(80, 10).iter().map(Line::text).collect()
    }

    #[test]
    fn the_current_item_is_chosen_first_and_a_word_ranks_prefixes_first() {
        let mut pick = Pick::new(Kind::Argument, "/profile ", list(), "");
        assert_eq!(pick.chosen().unwrap().label, "local");
        assert_eq!(
            texts(&pick),
            [
                "    fast   gpt-5-mini",
                "› * local  qwen · fast enough",
                "    fable  claude",
                "3/3"
            ]
        );
        // Detail matches too, but after labels that start with the word.
        pick.filter("FA");
        assert_eq!(
            texts(&pick),
            [
                "›   fast   gpt-5-mini",
                "    fable  claude",
                "  * local  qwen · fast enough",
                "3/3"
            ]
        );
        pick.filter("cla");
        assert_eq!(pick.chosen().unwrap().label, "fable");
        pick.filter("zzz");
        assert_eq!(pick.chosen(), None);
        assert_eq!(texts(&pick), ["0/3"]);
    }

    #[test]
    fn descriptions_start_in_one_column_unless_the_width_is_too_small() {
        let items = vec![
            item("effort [VALUE]", "set reasoning effort, or pick one", false),
            item("q", "quit", false),
        ];
        let pick = Pick::new(Kind::Command, "/", items.clone(), "");
        assert_eq!(
            texts(&pick),
            [
                "›   effort [VALUE]  set reasoning effort, or pick one",
                "    q               quit",
                "2/2",
            ]
        );
        // Too narrow to keep DETAIL_MIN columns after the labels: no padding.
        let narrow = pick.rows(4 + 14 + GAP + DETAIL_MIN - 1, 5);
        let narrow: Vec<_> = narrow.iter().map(Line::text).collect();
        assert_eq!(
            narrow,
            [
                "›   effort [VALUE]  set reasoning effor",
                "    q  quit",
                "2/2"
            ]
        );
    }

    #[test]
    fn moving_wraps_at_both_ends_and_the_rows_follow_the_choice() {
        let items: Vec<Item> = (0..20).map(|n| item(&format!("s{n}"), "", false)).collect();
        let mut pick = Pick::new(Kind::Argument, "/session ", items, "");
        pick.step(false);
        assert_eq!(pick.chosen().unwrap().label, "s19");
        pick.step(true);
        assert_eq!(pick.chosen().unwrap().label, "s0");
        for _ in 0..19 {
            pick.step(true);
        }
        assert_eq!(pick.chosen().unwrap().label, "s19");
        let rows = texts(&pick);
        assert_eq!(rows.len(), ROWS + 1, "bounded to ROWS");
        assert_eq!(rows.last().unwrap(), "20/20", "the count closes the list");
        assert_eq!(rows[rows.len() - 2], "›   s19");
        // A short terminal shows fewer, still with the choice and the count.
        let rows: Vec<_> = pick.rows(80, 3).iter().map(Line::text).collect();
        assert_eq!(rows[1..], ["›   s19", "20/20"]);
        assert_eq!(rows.len(), 3);
    }

    #[test]
    fn items_are_bounded_and_rows_fit_the_width() {
        let items = (0..ITEM_LIMIT + 5).map(|n| item(&n.to_string(), "", false));
        let pick = Pick::new(Kind::Argument, "", items.collect(), "");
        let count = pick.rows(80, 2)[1].text();
        assert_eq!(count, format!("{ITEM_LIMIT}/{ITEM_LIMIT}"));
        let long = vec![item("name", &"d".repeat(200), false)];
        let rows = Pick::new(Kind::Argument, "", long, "").rows(30, 5);
        assert!(rows.iter().all(|row| columns(&row.text()) <= 30));
    }

    #[test]
    fn children_fold_under_their_parent_and_the_arrows_turn_them() {
        let session = |value: &str, depth, current| Item {
            depth,
            ..item(value, "", current)
        };
        let items = vec![
            session("a", 0, false),
            session("a/x", 1, false),
            session("a/x/y", 2, false),
            session("b", 0, false),
            session("c", 0, false),
            session("c/z", 1, true),
        ];
        let mut pick = Pick::new(Kind::Argument, "/session ", items, "");
        // Children are folded, but never away from the current session.
        let shown = ["    ▸ a", "      b", "    ▾ c", "› *     c/z", "4/6"];
        assert_eq!(texts(&pick), shown);
        assert!(!pick.can_fold(true), "a leaf has nothing to unfold");
        // Folding a child folds its parent and chooses it.
        pick.fold(false);
        assert_eq!(pick.chosen().unwrap().value, "c");
        assert!(!pick.can_fold(false) && pick.can_fold(true));
        pick.choose(0);
        pick.fold(true);
        let values: Vec<_> = (pick.matches().iter())
            .map(|&i| pick.items[i].value.as_str())
            .collect();
        assert_eq!(values, ["a", "a/x", "b", "c"], "one level at a time");
        assert_eq!(pick.chosen().unwrap().value, "a");
        // A filtered list is flat: everything that matches, nothing folds.
        pick.filter("y");
        assert_eq!(pick.chosen().unwrap().value, "a/x/y");
        assert!(!pick.can_fold(false) && !pick.can_fold(true));
    }

    #[test]
    fn aliases_are_searchable_under_one_canonical_command() {
        let names = [("s", "session"), ("delete", "remove")];
        let names = names.map(|(alias, name)| (alias.to_owned(), name.to_owned()));
        let aliases = lh_core::command::Aliases::new(&names.into()).unwrap();
        let listed = commands(&aliases);
        assert_eq!(listed.len(), lh_core::command::entries().count());
        let values: Vec<_> = listed.iter().map(|item| item.value.as_str()).collect();
        assert!(!values.contains(&"s") && !values.contains(&"delete"));
        let session = listed.iter().find(|item| item.value == "session").unwrap();
        assert!(session.detail.ends_with("aliases: s"));
        let pick = Pick::new(Kind::Command, "/", listed, "delete");
        assert_eq!(pick.chosen().unwrap().value, "remove");
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct PickView {
    pub kind: Kind,
    pub head: String,
    pub word: String,
    pub first: usize,
    pub matches: usize,
    pub selected: usize,
    pub revision: u64,
    pub count: String,
    pub items: Vec<Item>,
}
