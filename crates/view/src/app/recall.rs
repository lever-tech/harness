//! The prompts written before, in any session.
//!
//! The owner keeps what people sent it, and a client asks for the prompts
//! each time it is connected. They are what Up steps back through in an
//! empty draft, in a session begun a moment ago as in an old one, and what
//! the `recall` command lists to put one in the draft.
use super::{
    App,
    menus::{self, Choice, Stage},
};
use crate::{menu::Menu, page};

impl App {
    /// The owner said what was written before, the newest first.
    pub(super) fn recalled(&mut self, mut prompts: Vec<String>) {
        prompts.reverse();
        self.written = prompts;

        let written = &self.written;

        for view in std::iter::once(&mut self.view).chain(self.hidden.values_mut()) {
            view.composer.recalls(written.iter().cloned());
        }
    }

    /// A prompt left the session shown: it is the newest of them, once,
    /// in every session.
    pub(super) fn wrote(&mut self, text: &str) {
        self.written.retain(|written| written != text);
        self.written.push(text.into());

        for view in self.hidden.values_mut() {
            view.composer.remember(text.into());
        }
    }

    /// Lists them, the newest first, to put the one chosen in the draft.
    pub(super) fn recall(&mut self) {
        if self.written.is_empty() {
            return self.tell("no prompt was written before".into());
        }

        let item = |text: &String| {
            // The list shows a first line: how much more there is.
            let aside = match text.lines().count() {
                0 | 1 => String::new(),
                lines => page::count(lines, "line"),
            };

            menus::item(text, "", aside, Choice::Text(text.clone()))
        };

        self.menus.push(Stage {
            menu: Menu::new(
                "recall · a prompt written before",
                self.written.iter().rev().map(item).collect(),
            ),
            text: None,
            held: None,
            sessions: false,
            search: None,
        });
    }
}
