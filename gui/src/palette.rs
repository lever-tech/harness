//! The one menu: commands, sessions, files, and whatever a command asks.
//!
//! It grows up from its query. The first row is the one against the query, and
//! the arrows read upward from there.
use lh_web::{action::Rings, coordinator::commands, state::Ask};
use rune::TextEdit;

use crate::{app::App, config::Theme, platform};

/// The rows drawn at once: a query finds what is past them.
const ROWS_MOST: usize = 100;

enum Kind {
    Commands,
    Sessions,
    Files,
    /// What a command needs before it runs, and the row it opens on.
    Ask(Ask, Option<usize>),
}

/// What taking a row does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pick {
    /// A command of the coordinator's, with what it was given.
    Run(String, Option<String>),
    Open(Option<String>),
    Mention(String),
    Own(Own),
}

/// The window's own commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Own {
    Sessions,
    Files,
    Attach,
    Sidebar,
    Usage,
    FoldAll,
    UnfoldAll,
    Theme(Theme),
    Rings(Rings),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub name: String,
    pub about: String,
    pub pick: Pick,
}

impl Item {
    fn new(name: impl Into<String>, about: impl Into<String>, pick: Pick) -> Self {
        Self {
            name: name.into(),
            about: about.into(),
            pick,
        }
    }
}

pub struct Palette {
    kind: Kind,
    pub edit: TextEdit,
    /// The row chosen, from the query up: none where what is typed is meant.
    pub at: Option<usize>,
}

impl Palette {
    fn new(kind: Kind, text: &str, at: Option<usize>) -> Self {
        let mut edit = TextEdit::new(text);
        edit.focused = true;

        Self { kind, edit, at }
    }

    pub fn commands() -> Self {
        Self::new(Kind::Commands, "", Some(0))
    }

    pub fn sessions() -> Self {
        Self::new(Kind::Sessions, "", Some(0))
    }

    pub fn files() -> Self {
        Self::new(Kind::Files, "", Some(0))
    }

    /// `now` is the value in force, which the menu opens on.
    pub fn ask(ask: Ask, now: Option<&str>) -> Self {
        let text = ask.text.clone();
        let at = match text {
            Some(_) => None,
            None => (ask.choices.iter())
                .position(|(_, value)| Some(value.as_str()) == now)
                .or(Some(0)),
        };

        Self::new(Kind::Ask(ask, at), &text.unwrap_or_default(), at)
    }

    /// What the query's place says while it is empty.
    pub fn hint(&self) -> &str {
        match &self.kind {
            Kind::Commands => "command",
            Kind::Sessions => "session",
            Kind::Files => "file",
            Kind::Ask(ask, _) => ask.hint.unwrap_or(ask.name),
        }
    }

    /// What is typed is the answer, rather than a filter.
    fn free(&self) -> bool {
        matches!(&self.kind, Kind::Ask(ask, _) if ask.text.is_some())
    }

    /// The rows that match, the best against the query.
    pub fn items(&self, app: &App) -> Vec<Item> {
        let all = match &self.kind {
            Kind::Commands => command_items(app),
            Kind::Sessions => (app.sessions.iter())
                .map(|row| Item::new(title(row), &row.summary, Pick::Open(Some(row.id.clone()))))
                .collect(),
            Kind::Files => (app.loadable.iter())
                .map(|file| Item::new(&file.name, &file.about, Pick::Mention(file.name.clone())))
                .collect(),
            Kind::Ask(ask, _) => (ask.choices.iter())
                .map(|(label, value)| {
                    Item::new(label, "", Pick::Run(ask.name.into(), Some(value.clone())))
                })
                .collect(),
        };
        let query = if self.free() {
            ""
        } else {
            self.edit.text.trim()
        };

        narrow(all, query)
    }

    /// The query changed: its best match is the one chosen.
    pub fn typed(&mut self) {
        self.at = match (&self.kind, self.free()) {
            (_, true) => None,
            (Kind::Ask(_, at), false) if self.edit.text.is_empty() => *at,
            _ => Some(0),
        };
    }

    /// Moves the choice, `up` being away from the query, and around the ends.
    pub fn step(&mut self, up: bool, count: usize) {
        if count == 0 {
            return;
        }

        self.at = Some(match (self.at, up) {
            (None, true) => 0,
            (None, false) | (Some(0), false) => count - 1,
            (Some(at), true) => (at + 1) % count,
            (Some(at), false) => at.min(count) - 1,
        });
    }

    /// What Enter means now.
    pub fn picked(&self, app: &App) -> Option<Pick> {
        match (&self.kind, self.at) {
            (Kind::Ask(ask, _), None) => {
                Some(Pick::Run(ask.name.into(), Some(self.edit.text.clone())))
            }
            (_, at) => (self.items(app).into_iter())
                .nth(at.unwrap_or(0))
                .map(|item| item.pick),
        }
    }
}

pub fn title(row: &lh_web::state::Row) -> &str {
    if row.name.is_empty() {
        &row.opening
    } else {
        &row.name
    }
}

fn command_items(app: &App) -> Vec<Item> {
    let session = app.state.selected.is_some();
    let own = |name: &str, about: &str, own| Item::new(name, about, Pick::Own(own));
    let mut items: Vec<_> = commands::listed()
        .filter(|(name, _)| !app.state.inert.iter().any(|inert| inert == name))
        .filter(|(name, _)| match *name {
            "stop" => app.state.stop_token.is_some(),
            "withdraw" => app.blocks.iter().any(|block| block.kind == "queued"),
            _ => true,
        })
        .map(|(name, about)| Item::new(name, about, Pick::Run(name.into(), None)))
        .collect();

    items.push(Item::new(
        "new session",
        "a session of the default profile",
        Pick::Open(None),
    ));
    if app.sessions.len() > 1 {
        items.push(own(
            "go to session",
            "every session, in the order it is listed",
            Own::Sessions,
        ));
    }
    items.push(own(
        "attach",
        "send a file along with the prompt",
        Own::Attach,
    ));
    if !app.loadable.is_empty() {
        items.push(own(
            "mention",
            "name a file of the profile's mounts",
            Own::Files,
        ));
    }
    if session && app.blocks.iter().any(|block| app.folds(block)) {
        items.push(own("fold all", "close everything that opens", Own::FoldAll));
        items.push(own(
            "unfold all",
            "open everything that opens",
            Own::UnfoldAll,
        ));
    }
    items.push(own("sidebar", "show or hide the sessions", Own::Sidebar));
    items.push(own(
        "stats",
        "usage: tokens, cost and speed of the models",
        Own::Usage,
    ));

    // A desktop's are its file's to say.
    if platform::KEEPS {
        items.extend([
            own(
                "theme: system",
                "the device's colours",
                Own::Theme(Theme::System),
            ),
            own(
                "theme: dark",
                "dark, whatever the device says",
                Own::Theme(Theme::Dark),
            ),
            own(
                "theme: light",
                "light, whatever the device says",
                Own::Theme(Theme::Light),
            ),
            own(
                "notify: all",
                "ring when a turn ends or needs you",
                Own::Rings(Rings::All),
            ),
            own(
                "notify: needed",
                "ring only when something waits for you",
                Own::Rings(Rings::Needed),
            ),
            own("notify: off", "never ring", Own::Rings(Rings::Off)),
        ]);
    }

    items
}

/// The items `query` finds: a name that begins with it, then one with a word
/// that does, then one that holds it, then one whose description does.
fn narrow(items: Vec<Item>, query: &str) -> Vec<Item> {
    let query = query.to_lowercase();
    let rank = |item: &Item| {
        let name = item.name.to_lowercase();

        if name.starts_with(&query) {
            Some(0)
        } else if name.split_whitespace().any(|word| word.starts_with(&query)) {
            Some(1)
        } else if name.contains(&query) {
            Some(2)
        } else if item.about.to_lowercase().contains(&query) {
            Some(3)
        } else {
            None
        }
    };

    let mut found: Vec<_> = (items.into_iter())
        .filter_map(|item| Some((rank(&item)?, item)))
        .collect();
    found.sort_by_key(|(rank, _)| *rank);
    found.truncate(ROWS_MOST);

    found.into_iter().map(|(_, item)| item).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asking(text: Option<&str>, choices: &[&str]) -> Ask {
        Ask {
            name: "effort",
            text: text.map(str::to_owned),
            choices: (choices.iter())
                .map(|name| ((*name).into(), (*name).into()))
                .collect(),
            hint: None,
            now: None,
        }
    }

    #[test]
    fn a_name_that_begins_with_the_query_is_against_it() {
        let item = |name: &str, about: &str| Item::new(name, about, Pick::Open(None));
        let items = vec![
            item("compact", "a stop for the context"),
            item("nonstop", ""),
            item("full stop", ""),
            item("stop", ""),
            item("zoom", ""),
        ];
        let found: Vec<_> = (narrow(items, "Stop").into_iter())
            .map(|item| item.name)
            .collect();

        assert_eq!(found, ["stop", "full stop", "nonstop", "compact"]);
    }

    #[test]
    fn a_setting_opens_on_what_it_is_now() {
        let mut palette = Palette::ask(asking(None, &["low", "high"]), Some("high"));
        assert_eq!(palette.at, Some(1));

        palette.step(true, 2);
        assert_eq!(palette.at, Some(0));
        palette.step(false, 2);
        assert_eq!(palette.at, Some(1));
    }

    #[test]
    fn what_is_typed_answers_until_a_choice_is_walked_to() {
        let palette = Palette::ask(asking(Some("a name"), &[]), None);

        assert_eq!(palette.at, None);
        assert!(palette.free());
    }

    #[test]
    fn a_step_over_nothing_chooses_nothing() {
        let mut palette = Palette::commands();
        palette.step(true, 0);

        assert_eq!(palette.at, Some(0));
    }

    #[test]
    fn the_rows_are_bounded() {
        let items = (0..ROWS_MOST * 2)
            .map(|at| Item::new(at.to_string(), "", Pick::Open(None)))
            .collect();

        assert_eq!(narrow(items, "").len(), ROWS_MOST);
    }
}
