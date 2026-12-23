//! The prompts written before, in any session.
//!
//! The owner keeps what people sent it, and a client asks for the prompts
//! each time it is connected. They are what Up steps back through in an
//! empty draft, in a session begun a moment ago as in an old one, and what
//! the `recall` command lists to put one in the draft.
use super::{
    App, Intent,
    menus::{self, Choice},
};
use crate::composer::RECALL_BYTES;
use lh_client::protocol::{Recalled, Up};
use lh_view::page;
use std::{collections::VecDeque, sync::Arc};

/// How many distinct prompts the recall menu holds.
const RECALL_COUNT: usize = 512;

/// A prompt written before, as recall holds it.
#[derive(Clone)]
pub(super) struct Written {
    pub(super) text: Arc<str>,
    /// It was dropped from a draft and nothing took it: a list says so, and
    /// the two are told apart wherever they are shown.
    pub(super) unsent: bool,
}

impl Written {
    fn of(recalled: Recalled) -> Self {
        Self {
            text: Arc::from(recalled.text),
            unsent: recalled.unsent,
        }
    }
}

impl App {
    /// The owner said what was written before, the newest first.
    pub(super) fn recalled(&mut self, prompts: Vec<Recalled>) {
        self.written = prompts.into_iter().rev().map(Written::of).collect();
        trim_recall(&mut self.written);

        let written = self.written.iter().map(|written| written.text.clone());

        for view in std::iter::once(&mut self.view).chain(self.hidden.values_mut()) {
            view.composer.recalls(written.clone());
        }
    }

    /// A prompt left the session shown: it is the newest of them, once,
    /// in every session.
    pub(super) fn wrote(&mut self, text: &str) {
        let text: Arc<str> = Arc::from(text);
        self.written.retain(|written| written.text != text);
        self.written.push_back(Written {
            text,
            unsent: false,
        });
        trim_recall(&mut self.written);

        let newest = self.written.back().map(|written| written.text.clone());

        for view in self.hidden.values_mut() {
            if let Some(text) = &newest {
                view.composer.remember_shared(text.clone());
            }
        }
    }

    /// What was typed in `session` and given up unsent, by clearing the
    /// draft or putting the session away: it is kept with the prompts
    /// written before as one nobody sent, so that it can be taken again.
    pub(super) fn dropped(&mut self, session: &str, text: String, intents: &mut Vec<Intent>) {
        if text.trim().is_empty() {
            return;
        }
        if self.lost.is_none() {
            intents.push(Intent::Send(Up::Unsent {
                session: session.to_owned(),
                text: text.clone(),
            }));
        }

        let text: Arc<str> = Arc::from(text);
        self.written.retain(|written| written.text != text);
        self.written.push_back(Written {
            text: text.clone(),
            unsent: true,
        });
        trim_recall(&mut self.written);

        // The nearest to recall in every session, as a prompt sent is: what
        // was cleared is a step back from an empty draft.
        for view in std::iter::once(&mut self.view).chain(self.hidden.values_mut()) {
            view.composer.remember_shared(text.clone());
        }
    }

    /// Lists them, the newest first, to put the one chosen in the draft.
    pub(super) fn recall(&mut self) {
        if self.written.is_empty() {
            return self.tell("no prompt was written before".into());
        }

        let item = |written: &Written| {
            // The list shows a first line: how much more there is, and that
            // nothing ever sent this one.
            let lines = match written.text.lines().count() {
                0 | 1 => String::new(),
                lines => page::count(lines, "line"),
            };
            let aside = match (written.unsent, lines.is_empty()) {
                (true, _) => ["unsent", &lines[..]]
                    .join(" · ")
                    .trim_end_matches(" · ")
                    .to_owned(),
                (false, _) => lines,
            };

            menus::item(&written.text, "", aside, Choice::Text(written.text.clone()))
        };

        self.menus.push(menus::listed(
            "recall · a prompt written before",
            self.written.iter().rev().map(item).collect(),
        ));
    }
}

/// Whether the prompts written before hold `text`: what a client says is in
/// recall is what the owner recalled, and nothing else is said to be.
pub(super) fn recalls(written: &VecDeque<Written>, text: &str) -> bool {
    written.iter().any(|written| &*written.text == text)
}

fn trim_recall(written: &mut VecDeque<Written>) {
    let mut bytes = written
        .iter()
        .map(|written| written.text.len())
        .sum::<usize>();
    while written.len() > RECALL_COUNT || bytes > RECALL_BYTES {
        let Some(oldest) = written.pop_front() else {
            break;
        };
        bytes -= oldest.text.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recall_keeps_the_newest_text_within_both_bounds() {
        let written = |text: Arc<str>| Written {
            text,
            unsent: false,
        };
        let mut prompts = (0..=RECALL_COUNT)
            .map(|n| written(Arc::from(n.to_string())))
            .collect::<VecDeque<Written>>();
        trim_recall(&mut prompts);
        assert_eq!(prompts.len(), RECALL_COUNT);
        assert_eq!(prompts[0].text.as_ref(), "1");

        let old = written(Arc::from("a".repeat(RECALL_BYTES / 2)));
        let new = written(Arc::from("b".repeat(RECALL_BYTES / 2)));
        let mut prompts = VecDeque::from([old, new.clone(), written(Arc::from("one more"))]);
        trim_recall(&mut prompts);
        assert_eq!(prompts.len(), 2);
        assert!(Arc::ptr_eq(&prompts[0].text, &new.text));
    }
}
