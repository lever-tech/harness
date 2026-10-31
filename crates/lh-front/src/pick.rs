//! A list to pick from under the prompt. The word being typed filters it;
//! the arrows move through it. Plain state: the caller acts on the pick.
use crate::{
    line::{Line, Style, clip, safe},
    width::columns,
};
use lh_core::command::{Aliases, entries};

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
/// Items kept; the rest are left out, so a list stays bounded.
pub const ITEM_LIMIT: usize = 1024;

/// One choice: `value` goes into the prompt, `label` and `detail` are shown
/// and filtered by, and `current` marks what is in use.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Item {
    pub value: String,
    pub label: String,
    pub detail: String,
    pub current: bool,
    /// A session another view runs: it shows a spinner and says so first.
    pub running: bool,
    /// A session that finished and was not shown since: it ticks.
    pub done: bool,
}

/// What a pick does with its value once it is in the prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A `/` command name: Enter runs it, Tab leaves it to finish.
    Command,
    /// A `/` command's argument, which may hold spaces.
    Argument,
    /// A `$` snippet name: Enter expands it.
    Snippet,
    /// Every command, opened over the prompt: Enter fills the prompt and
    /// never sends it.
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
}
impl Pick {
    pub fn new(kind: Kind, head: &str, mut items: Vec<Item>, word: &str) -> Self {
        items.truncate(ITEM_LIMIT);
        let mut pick = Self {
            kind,
            start: head.len(),
            head: head.into(),
            items,
            word: word.into(),
            selected: 0,
        };
        pick.selected = pick.first();
        pick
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
    /// Move the choice one row, stopping at the ends.
    pub fn step(&mut self, down: bool) {
        let last = self.matches().len().saturating_sub(1);
        self.selected = match down {
            true => (self.selected + 1).min(last),
            false => self.selected.saturating_sub(1),
        };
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
    /// absolute index a `Msg::Choose` would name against `first`.
    pub fn state(&self) -> serde_json::Value {
        let matches = self.matches();
        let shown = ROWS.min(matches.len().max(1));
        let first = self.selected.saturating_sub(shown - 1);
        serde_json::json!({
            "kind": match self.kind {
                Kind::Command => "command",
                Kind::Argument => "argument",
                Kind::Snippet => "snippet",
                Kind::Palette => "palette",
            },
            "head": self.head,
            "word": self.word,
            "first": first,
            "matches": matches.len(),
            "selected": self.selected,
            "items": (matches.iter().skip(first).take(shown)).map(|index| {
                let item = &self.items[*index];
                serde_json::json!({
                    "value": item.value,
                    "label": item.label,
                    "detail": item.detail,
                    "current": item.current,
                    "running": item.running,
                    "done": item.done,
                })
            }).collect::<Vec<_>>(),
        })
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
            .map(|&index| columns(&safe(&self.items[index].label)))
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
            let label = safe(&item.label);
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

/// Every `/` command as a pick item: the name a `value` holds, the usage a
/// label shows, and the one line that says what it does. An alias follows the
/// command it runs and says whose name it is.
pub fn commands(aliases: &Aliases) -> Vec<Item> {
    let item = |name: &str, usage: String, detail: String| Item {
        value: name.into(),
        label: usage,
        detail,
        ..Item::default()
    };
    let mut items: Vec<Item> = (entries())
        .map(|(name, usage, what)| item(name, usage.into(), what.into()))
        .collect();
    for (alias, command, argument) in aliases.rows() {
        let what = (entries())
            .find(|(name, _, _)| *name == command)
            .map(|(_, _, what)| what);
        let usage = match argument {
            Some(argument) => format!("{alias} {argument}"),
            None => alias.to_owned(),
        };
        items.push(item(
            alias,
            usage,
            format!("/{command}: {}", what.unwrap_or_default()),
        ));
    }
    items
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
            texts(&pick)[..2],
            [
                "›   effort [VALUE]  set reasoning effort, or pick one",
                "    q               quit",
            ]
            .map(String::from)
        );
        // Too narrow to keep DETAIL_MIN columns after the labels: no padding.
        let narrow = pick.rows(4 + 14 + GAP + DETAIL_MIN - 1, 5);
        assert_eq!(narrow[0].text(), "›   effort [VALUE]  set reasoning effor");
        assert_eq!(narrow[1].text(), "    q  quit");
        assert_eq!(narrow[2].text(), "2/2");
    }

    #[test]
    fn moving_stops_at_the_ends_and_the_rows_follow_the_choice() {
        let items: Vec<Item> = (0..20).map(|n| item(&format!("s{n}"), "", false)).collect();
        let mut pick = Pick::new(Kind::Argument, "/session ", items, "");
        pick.step(false);
        assert_eq!(pick.chosen().unwrap().label, "s0");
        for _ in 0..30 {
            pick.step(true);
        }
        assert_eq!(pick.chosen().unwrap().label, "s19");
        let rows = texts(&pick);
        assert_eq!(rows.len(), ROWS + 1, "bounded to ROWS");
        assert_eq!(rows.last().unwrap(), "20/20", "the count closes the list");
        assert_eq!(rows[rows.len() - 2], "›   s19");
        // A short terminal shows fewer, still with the choice and the count.
        let rows = pick.rows(80, 3);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].text(), "›   s19");
        assert_eq!(rows[2].text(), "20/20");
    }

    #[test]
    fn items_are_bounded_and_rows_fit_the_width() {
        let items = (0..ITEM_LIMIT + 5).map(|n| item(&n.to_string(), "", false));
        let pick = Pick::new(Kind::Argument, "", items.collect(), "");
        assert_eq!(
            pick.rows(80, 2)[1].text(),
            format!("{ITEM_LIMIT}/{ITEM_LIMIT}")
        );
        let long = vec![item("name", &"d".repeat(200), false)];
        let pick = Pick::new(Kind::Argument, "", long, "");
        assert!(
            pick.rows(30, 5)
                .iter()
                .all(|row| columns(&row.text()) <= 30)
        );
    }

    #[test]
    fn the_command_list_shows_each_alias_after_the_commands() {
        let aliases = lh_core::command::Aliases::new(&std::collections::BTreeMap::from([
            ("s".to_owned(), "session".to_owned()),
            ("delete".to_owned(), "remove".to_owned()),
        ]))
        .unwrap();
        // Each alias follows the commands, with the usage its command takes
        // and whose name it is.
        let listed = commands(&aliases);
        assert_eq!(listed.len(), lh_core::command::entries().count() + 2);
        let an_alias = |name: &str| (listed.iter()).find(|item| item.value == name).unwrap();
        assert_eq!(an_alias("s").label, "s [TEXT]");
        assert_eq!(
            an_alias("s").detail,
            "/session: open a session by id, name, or profile, or pick one"
        );
        assert_eq!(an_alias("delete").label, "delete");
    }
}
