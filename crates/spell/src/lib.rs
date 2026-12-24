//! Which words of a draft are misspelled, and what was likely meant.
//!
//! The dictionaries are Hunspell's, the ones a system's office and browser
//! already use, and they arrive as bytes: finding them on a disk is the
//! host's. An American English one is built in, for a machine that has none.
//!
//! A draft is a prompt, and much of a prompt is no prose. What looks like
//! code, a path, a name or a language no dictionary is held for is passed
//! over: a mark that is wrong costs more than one that is missing.
#![deny(unreachable_pub, clippy::pub_use)]

mod encoding;
mod prose;

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
};

/// The name of the dictionary that is built in.
pub const BUNDLED: &str = "en_US";

/// Words every developer writes and no English dictionary has.
const TECH: &str = include_str!("../dictionary/tech.txt");

/// The words checked before and what was found of them, at most.
const MEMO: usize = 4096;

/// The words a person may teach, and the bytes of one.
pub const WORDS: usize = 16 * 1024;
pub const WORD_BYTES: usize = 128;

/// The corrections offered for a word, at most.
const SUGGESTIONS: usize = 8;

/// The words of a line that are enough to tell its language by.
const TELLING: usize = 5;

/// The alphabets a dictionary may be of. A word in any other one is not
/// checked, whatever is installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Script {
    Latin,
    Greek,
    Cyrillic,
    Hebrew,
    Arabic,
}

impl Script {
    fn of(ch: char) -> Option<Self> {
        match ch {
            'a'..='z' | 'A'..='Z' | '\u{c0}'..='\u{24f}' | '\u{1e00}'..='\u{1eff}' => {
                Some(Self::Latin)
            }
            '\u{370}'..='\u{3ff}' | '\u{1f00}'..='\u{1fff}' => Some(Self::Greek),
            '\u{400}'..='\u{52f}' => Some(Self::Cyrillic),
            '\u{590}'..='\u{5ff}' => Some(Self::Hebrew),
            '\u{600}'..='\u{6ff}' => Some(Self::Arabic),
            _ => None,
        }
    }

    /// The script of most of a dictionary's words. A Russian one lists a few
    /// Latin names, and does not know English for that.
    fn most(dic: &str) -> Option<Self> {
        const ALL: [Script; 5] = [
            Script::Latin,
            Script::Greek,
            Script::Cyrillic,
            Script::Hebrew,
            Script::Arabic,
        ];
        let mut counts = [0usize; ALL.len()];

        for script in dic
            .lines()
            .filter_map(|word| word.chars().find_map(Self::of))
        {
            counts[script as usize] += 1;
        }

        (ALL.into_iter())
            .max_by_key(|script| counts[*script as usize])
            .filter(|script| counts[*script as usize] > 0)
    }
}

/// One language's words and how they bend.
pub struct Dictionary {
    script: Script,
    words: spellbook::Dictionary,
}

impl Dictionary {
    /// The dictionary an `.aff` and its `.dic` hold; none where they are in
    /// an encoding, a form or an alphabet that is not known here.
    pub fn read(aff: &[u8], dic: &[u8]) -> Option<Self> {
        let encoding = encoding::named(aff);
        let aff = encoding::decode(aff, &encoding)?;
        let dic = encoding::decode(dic, &encoding)?;

        Some(Self {
            script: Script::most(&dic)?,
            words: spellbook::Dictionary::new(&aff, &dic).ok()?,
        })
    }

    /// The American English that is built in.
    pub fn bundled() -> Option<Self> {
        Self::read(
            include_bytes!("../dictionary/en_US.aff"),
            include_bytes!("../dictionary/en_US.dic"),
        )
    }
}

/// The dictionaries a draft is checked by, together: a word one of them has
/// is a word, so that a person who writes in two languages is wrong in
/// neither.
pub struct Speller {
    dictionaries: Vec<Dictionary>,
    /// The words that are right whatever a dictionary says, in lower case.
    known: HashSet<String>,
    memo: HashMap<String, bool>,
}

impl Speller {
    /// A speller of `dictionaries`, the first of them the person's own
    /// language, and of the `words` they taught before.
    pub fn new<'a>(
        dictionaries: Vec<Dictionary>,
        words: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let mut speller = Self {
            dictionaries,
            known: TECH.lines().map(str::to_owned).collect(),
            memo: HashMap::new(),
        };

        for word in words {
            speller.learn(word);
        }
        speller
    }

    /// Holds `word` for right from here on, and says whether it is new.
    pub fn learn(&mut self, word: &str) -> bool {
        let word = plain(word.trim()).to_lowercase();
        let fits = !word.is_empty() && word.len() <= WORD_BYTES && self.known.len() < WORDS;

        self.memo.clear();
        fits && self.known.insert(word)
    }

    /// The misspelled words of `text` in or across `within`, in order. The
    /// word the caret stands right behind is still being typed, and is left
    /// alone. A line most of whose words are wrong is in a language no
    /// dictionary is held for, and has none.
    pub fn misspelled(
        &mut self,
        text: &str,
        within: Range<usize>,
        caret: Option<usize>,
    ) -> Vec<Range<usize>> {
        let mut wrong = Vec::new();

        for line in prose::lines(text, within) {
            let before = wrong.len();
            let mut checked = 0;

            for word in line {
                let typing = caret == Some(word.end);

                if typing || !self.covers(&text[word.clone()]) {
                    continue;
                }
                checked += 1;
                if !self.right(&text[word.clone()]) {
                    wrong.push(word);
                }
            }

            if checked >= TELLING && (wrong.len() - before) * 2 > checked {
                wrong.truncate(before);
            }
        }

        wrong
    }

    /// The words `word` was likely meant to be, the likeliest first.
    pub fn suggest(&self, word: &str) -> Vec<String> {
        let word = plain(word);
        let script = word.chars().find_map(Script::of);
        let mut found: Vec<String> = Vec::new();

        for dictionary in &self.dictionaries {
            if Some(dictionary.script) != script {
                continue;
            }

            let mut meant = Vec::new();
            dictionary.words.suggest(&word, &mut meant);

            for meant in meant {
                if !found.contains(&meant) {
                    found.push(meant);
                }
            }
        }

        found.truncate(SUGGESTIONS);
        found
    }

    /// Whether a dictionary is held for the alphabet `word` is in, every
    /// letter of it.
    fn covers(&self, word: &str) -> bool {
        let mut scripts = (word.chars())
            .filter(|ch| ch.is_alphabetic() && *ch != '\u{2bc}')
            .map(Script::of);
        let Some(Some(first)) = scripts.next() else {
            return false;
        };

        scripts.all(|script| script == Some(first))
            && (self.dictionaries.iter()).any(|dictionary| dictionary.script == first)
    }

    fn right(&mut self, word: &str) -> bool {
        if let Some(right) = self.memo.get(word) {
            return *right;
        }

        // An English dictionary lists the possessive of some nouns only.
        let plain = plain(word);
        let owner = plain.strip_suffix("'s").unwrap_or(&plain);
        let right = self.knows(&plain.to_lowercase())
            || (self.dictionaries.iter())
                .any(|dictionary| dictionary.words.check(&plain) || dictionary.words.check(owner));

        if self.memo.len() >= MEMO {
            self.memo.clear();
        }
        self.memo.insert(word.to_owned(), right);
        right
    }

    /// Whether `word` is one taught, or one of those with an ending on it.
    fn knows(&self, word: &str) -> bool {
        let stem = word.strip_suffix("'s").or_else(|| word.strip_suffix('s'));

        self.known.contains(word) || stem.is_some_and(|stem| self.known.contains(stem))
    }
}

/// `word` with the apostrophe the dictionaries write.
fn plain(word: &str) -> String {
    word.replace(['\u{2019}', '\u{2bc}'], "'")
}

#[cfg(test)]
mod tests;
