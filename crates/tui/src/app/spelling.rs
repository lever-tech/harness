//! The misspelled words of the draft: one corrected at a time, or taken for a
//! word from then on.
use super::{App, Intent, menus};
use menus::Choice;
use std::ops::Range;

/// How far either side of the caret a misspelled word is looked for: a draft
/// is as long as a person pastes it, and the keys wait for the answer.
const NEAR: usize = 64 * 1024;

/// A word of the draft no dictionary has, and where it stands.
#[derive(Clone, Debug)]
pub(super) struct Misspelled {
    at: Range<usize>,
    word: String,
}

impl App {
    /// Lists what the misspelled word nearest the caret was meant to be, and
    /// last the choice to take it for a word.
    pub(super) fn spell(&mut self) {
        let Some(speller) = self.speller.as_mut() else {
            return self.tell("no dictionary checks the draft".into());
        };

        let composer = &self.view.composer;
        let (text, caret) = (composer.text(), composer.caret());
        let near = caret.saturating_sub(NEAR)..caret.saturating_add(NEAR);
        let found = speller.misspelled(text, near, None);

        // The one the caret stands in or against, else the last one written
        // before it, else the next.
        let behind = found.iter().rfind(|range| range.start <= caret);
        let Some(at) = behind.or(found.first()).cloned() else {
            return self.tell("no misspelled word here".into());
        };

        let wrong = Misspelled {
            word: text[at.clone()].to_owned(),
            at,
        };
        let learn = Choice::Learn(wrong.word.clone());
        let mut items: Vec<_> = (speller.suggest(&wrong.word).into_iter())
            .map(|with| {
                let wrong = wrong.clone();

                menus::item(
                    &with.clone(),
                    "",
                    String::new(),
                    Choice::Correct { wrong, with },
                )
            })
            .collect();

        items.push(menus::item(
            "add",
            "to your own words",
            String::new(),
            learn,
        ));
        (self.menus).push(menus::listed(&format!("spell · {}", wrong.word), items));
    }

    /// Puts `with` in place of a misspelled word, unless the draft was
    /// changed under the menu by another client.
    pub(super) fn correct(&mut self, wrong: &Misspelled, with: &str) {
        let composer = &mut self.view.composer;

        if composer.text().get(wrong.at.clone()) != Some(&wrong.word) {
            return self.tell("the draft has changed since".into());
        }
        if composer.put(wrong.at.clone(), with).is_err() {
            self.tell("the draft is at its size limit".into());
        }
    }

    /// Takes `word` for a word here, and has it kept for the next client.
    pub(super) fn learn(&mut self, word: String, intents: &mut Vec<Intent>) {
        if (self.speller.as_mut()).is_some_and(|speller| speller.learn(&word)) {
            intents.push(Intent::Learn(word));
        } else {
            self.tell_problem("not added: your words are at their limit".into());
        }
    }
}
