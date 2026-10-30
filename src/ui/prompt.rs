//! The prompt: the portable core's, re-exported. The fuzzed model test stays
//! here, beside the crate's own test support.
pub use lh_core::prompt::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Rng, fuzz};
    use lh_core::keys::{Code, Key};

    /// The text and cursor as characters: what the plain keys must do.
    struct Model {
        chars: Vec<char>,
        cursor: usize,
    }
    impl Model {
        fn of(prompt: &Prompt) -> Self {
            Self {
                chars: prompt.text.chars().collect(),
                cursor: prompt.text[..prompt.cursor].chars().count(),
            }
        }
        fn line_start(&self) -> usize {
            let before = self.chars[..self.cursor].iter().rposition(|&c| c == '\n');
            before.map_or(0, |i| i + 1)
        }
        fn line_end(&self) -> usize {
            let after = self.chars[self.cursor..].iter().position(|&c| c == '\n');
            after.map_or(self.chars.len(), |i| self.cursor + i)
        }
        fn word_start(&self) -> usize {
            let mut at = self.cursor;
            while at > 0 && self.chars[at - 1].is_whitespace() {
                at -= 1;
            }
            while at > 0 && !self.chars[at - 1].is_whitespace() {
                at -= 1;
            }
            at
        }
        fn remove(&mut self, start: usize, end: usize) {
            self.chars.drain(start..end);
            self.cursor = start;
        }
        fn insert(&mut self, text: &str) {
            let chars: Vec<char> = text.chars().collect();
            let at = self.cursor;
            self.cursor += chars.len();
            self.chars.splice(at..at, chars);
        }
    }
    fn text(rng: &mut Rng) -> String {
        let parts = ["a", " ", "é", "😀", "\n", "\t", "\r\n", "\x1b[A", "word "];
        (0..rng.below(6)).map(|_| *rng.pick(&parts)).collect()
    }
    /// A random boundary in `prompt`.
    fn boundary(rng: &mut Rng, prompt: &Prompt) -> usize {
        let mut at = rng.below(prompt.text.len() + 1);
        while !prompt.text.is_char_boundary(at) {
            at -= 1;
        }
        at
    }
    /// Random keys and edits do what plain editing means.
    #[test]
    fn random_edits_match_a_model() {
        fuzz(300, |rng| {
            let mut prompt = Prompt::default();
            for _ in 0..rng.below(80) {
                let mut model = Model::of(&prompt);
                let (len, chars) = (model.chars.len(), model.cursor);
                let mut modeled = true;
                let key = |prompt: &mut Prompt, code, control, shift| {
                    let key = Key {
                        control,
                        shift,
                        ..Key::new(code)
                    };
                    // Only typing can fail, and only past the limit.
                    let typed = match code {
                        Code::Char(ch) if !control => ch.len_utf8(),
                        Code::Enter | Code::Tab => 1,
                        _ => 0,
                    };
                    let fits = prompt.text.len() + typed <= INPUT_LIMIT;
                    assert_eq!(prompt.key(key).is_ok(), fits);
                    fits
                };
                let op = rng.below(22);
                match op {
                    0..=5 => {
                        let ch = *rng.pick(&['a', ' ', 'é', '😀', 'Z']);
                        if key(&mut prompt, Code::Char(ch), false, false) {
                            model.insert(&ch.to_string());
                        }
                    }
                    6 => {
                        if key(&mut prompt, Code::Enter, false, false) {
                            model.insert("\n");
                        }
                    }
                    7 => {
                        if key(&mut prompt, Code::Tab, false, false) {
                            model.insert("\t");
                        }
                    }
                    8 => {
                        key(&mut prompt, Code::Backspace, false, false);
                        if chars > 0 {
                            model.remove(chars - 1, chars);
                        }
                    }
                    9 => {
                        key(&mut prompt, Code::Delete, false, false);
                        if chars < len {
                            model.chars.remove(chars);
                        }
                    }
                    10 => {
                        key(&mut prompt, Code::Left, false, false);
                        model.cursor = chars.saturating_sub(1);
                    }
                    11 => {
                        key(&mut prompt, Code::Right, false, false);
                        model.cursor = (chars + 1).min(len);
                    }
                    12 => {
                        let (code, control) =
                            *rng.pick(&[(Code::Home, false), (Code::Char('a'), true)]);
                        key(&mut prompt, code, control, false);
                        model.cursor = model.line_start();
                    }
                    13 => {
                        key(&mut prompt, Code::End, false, false);
                        model.cursor = model.line_end();
                    }
                    14 => {
                        key(&mut prompt, Code::Char('u'), true, false);
                        model.remove(model.line_start(), chars);
                    }
                    15 => {
                        key(&mut prompt, Code::Char('w'), true, false);
                        model.remove(model.word_start(), chars);
                    }
                    16 => {
                        let code = *rng.pick(&[Code::Up, Code::Down]);
                        key(&mut prompt, code, false, false);
                        modeled = false;
                    }
                    17 => {
                        let text = if rng.chance(5) {
                            "x".repeat(rng.range(INPUT_LIMIT - 8..=INPUT_LIMIT))
                        } else {
                            text(rng)
                        };
                        let cleaned = clean(&text);
                        let fits = prompt.text.len() + cleaned.len() <= INPUT_LIMIT;
                        assert_eq!(prompt.insert(&text).is_ok(), fits);
                        if fits {
                            model.insert(&cleaned);
                        }
                    }
                    18 => {
                        let (a, b) = (boundary(rng, &prompt), boundary(rng, &prompt));
                        let (start, end) = (a.min(b), a.max(b));
                        let count = |at: usize| prompt.text[..at].chars().count();
                        let range = count(start)..count(end);
                        let text = text(rng);
                        prompt.splice(start, end, &text).unwrap();
                        // Replacing nothing with nothing is no change.
                        if !(range.is_empty() && clean(&text).is_empty()) {
                            model.cursor = range.start + clean(&text).chars().count();
                            model.chars.splice(range, clean(&text).chars());
                        }
                    }
                    19 => {
                        let text = text(rng);
                        match rng.below(3) {
                            0 => prompt.set(text.clone()),
                            1 => prompt.replace(text.clone()),
                            _ => prompt.remember(&text),
                        }
                        modeled = false;
                    }
                    20 => {
                        prompt.sent();
                        modeled = false;
                    }
                    _ => {
                        // Ctrl-Z is no key here: it changes nothing.
                        key(&mut prompt, Code::Char('z'), true, rng.chance(50));
                    }
                }
                assert!(prompt.text.is_char_boundary(prompt.cursor));
                if modeled {
                    let model_text: String = model.chars.iter().collect();
                    assert_eq!(prompt.text, model_text, "op {op}");
                    let cursor = prompt.text[..prompt.cursor].chars().count();
                    assert_eq!(cursor, model.cursor, "op {op}: {:?}", prompt.text);
                }
            }
        });
    }
}
