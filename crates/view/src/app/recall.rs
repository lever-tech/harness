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
use crate::{composer::RECALL_BYTES, menu::Menu, page};
use std::{collections::VecDeque, sync::Arc};

/// How many distinct prompts the recall menu holds.
const RECALL_COUNT: usize = 512;

impl App {
    /// The owner said what was written before, the newest first.
    pub(super) fn recalled(&mut self, prompts: Vec<String>) {
        self.written = prompts.into_iter().rev().map(Arc::from).collect();
        trim_recall(&mut self.written);

        let written = &self.written;

        for view in std::iter::once(&mut self.view).chain(self.hidden.values_mut()) {
            view.composer.recalls(written.iter().cloned());
        }
    }

    /// A prompt left the session shown: it is the newest of them, once,
    /// in every session.
    pub(super) fn wrote(&mut self, text: &str) {
        let text: Arc<str> = Arc::from(text);
        self.written.retain(|written| written != &text);
        self.written.push_back(text.clone());
        trim_recall(&mut self.written);

        for view in self.hidden.values_mut() {
            view.composer.remember_shared(text.clone());
        }
    }

    /// Lists them, the newest first, to put the one chosen in the draft.
    pub(super) fn recall(&mut self) {
        if self.written.is_empty() {
            return self.tell("no prompt was written before".into());
        }

        let item = |text: &Arc<str>| {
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

fn trim_recall(written: &mut VecDeque<Arc<str>>) {
    let mut bytes = written.iter().map(|text| text.len()).sum::<usize>();
    while written.len() > RECALL_COUNT || bytes > RECALL_BYTES {
        let Some(oldest) = written.pop_front() else {
            break;
        };
        bytes -= oldest.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recall_keeps_the_newest_text_within_both_bounds() {
        let mut prompts = (0..=RECALL_COUNT)
            .map(|n| Arc::from(n.to_string()))
            .collect::<VecDeque<Arc<str>>>();
        trim_recall(&mut prompts);
        assert_eq!(prompts.len(), RECALL_COUNT);
        assert_eq!(prompts[0].as_ref(), "1");

        let old: Arc<str> = Arc::from("a".repeat(RECALL_BYTES / 2));
        let new: Arc<str> = Arc::from("b".repeat(RECALL_BYTES / 2));
        let mut prompts = VecDeque::from([old, new.clone(), Arc::from("one more")]);
        trim_recall(&mut prompts);
        assert_eq!(prompts.len(), 2);
        assert!(Arc::ptr_eq(&prompts[0], &new));
    }
}
