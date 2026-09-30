//! The prompt editor: text, cursor, undo, and vim normal-mode commands.
//! Positions are byte offsets on character boundaries.
use crate::error::{Error, Result};
use std::{iter::Peekable, str::Chars};

pub const INPUT_LIMIT: usize = 256 * 1024;
const UNDO_LIMIT: usize = 32;
/// Larger counts are clamped, so every command stays bounded.
const COUNT_LIMIT: usize = 9999;
const OBJECTS: &str = "wW\"'`()b[]{}B<>";
/// Keys that act at once; `v : / n N .` are handled by the caller.
const KEYS: &str = "pPJ~uiaIAoOv:/nN.";

fn class(ch: char, big: bool) -> u8 {
    if ch.is_whitespace() {
        0
    } else if big || ch.is_alphanumeric() || ch == '_' {
        1
    } else {
        2
    }
}

/// Keep multiline text, never terminal escape sequences.
pub fn clean(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Motion {
    /// `h l w b e W B E 0 ^ $ j k G`
    Key(char),
    /// `gg`
    Top,
    /// `f F t T` and the character.
    Find(char, char),
    /// `;`, or `,` when reversed.
    Again(bool),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Motion(Motion),
    /// Inner (`i`) or around (`a`), and the object character.
    Object(bool, char),
    /// The operator doubled: whole lines.
    Lines,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    Move(Motion),
    /// `d`, `c`, or `y`.
    Operate(char, Target),
    Replace(char),
    Key(char),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Command {
    pub count: Option<usize>,
    pub act: Act,
}
pub enum Parsed {
    Pending,
    Invalid,
    Done(Command),
}

/// Parse normal-mode keys typed so far:
/// `[count] (motion | r char | key | operator [count] (motion | i/a object | operator))`.
pub fn parse(keys: &str) -> Parsed {
    let mut chars = keys.chars().peekable();
    let first = count(&mut chars);
    let Some(key) = chars.next() else {
        return Parsed::Pending;
    };
    let alias = match key {
        'x' => Some(('d', Target::Motion(Motion::Key('l')))),
        'X' => Some(('d', Target::Motion(Motion::Key('h')))),
        's' => Some(('c', Target::Motion(Motion::Key('l')))),
        'S' => Some(('c', Target::Lines)),
        'D' => Some(('d', Target::Motion(Motion::Key('$')))),
        'C' => Some(('c', Target::Motion(Motion::Key('$')))),
        'Y' => Some(('y', Target::Motion(Motion::Key('$')))),
        _ => None,
    };
    let (count, act) = if let Some((operator, target)) = alias {
        (first, Act::Operate(operator, target))
    } else if matches!(key, 'd' | 'c' | 'y') {
        let second = count(&mut chars);
        let count = match (first, second) {
            (Some(a), Some(b)) => Some((a * b).min(COUNT_LIMIT)),
            (a, b) => a.or(b),
        };
        let target = match chars.next() {
            None => return Parsed::Pending,
            Some(ch) if ch == key => Target::Lines,
            Some(ch @ ('i' | 'a')) => match chars.next() {
                None => return Parsed::Pending,
                Some(object) if OBJECTS.contains(object) => Target::Object(ch == 'i', object),
                Some(_) => return Parsed::Invalid,
            },
            Some(ch) => match motion(ch, &mut chars) {
                Some(Some(motion)) => Target::Motion(motion),
                Some(None) => return Parsed::Invalid,
                None => return Parsed::Pending,
            },
        };
        (count, Act::Operate(key, target))
    } else if key == 'r' {
        match chars.next() {
            None => return Parsed::Pending,
            Some(ch) => (first, Act::Replace(ch)),
        }
    } else if KEYS.contains(key) {
        (first, Act::Key(key))
    } else {
        match motion(key, &mut chars) {
            Some(Some(motion)) => (first, Act::Move(motion)),
            Some(None) => return Parsed::Invalid,
            None => return Parsed::Pending,
        }
    };
    if chars.next().is_some() {
        return Parsed::Invalid;
    }
    Parsed::Done(Command { count, act })
}
fn count(chars: &mut Peekable<Chars>) -> Option<usize> {
    let mut count: Option<usize> = None;
    // A leading 0 is a motion, not a count.
    while let Some(digit) = chars.peek().and_then(|c| c.to_digit(10)) {
        if count.is_none() && digit == 0 {
            break;
        }
        count = Some((count.unwrap_or(0) * 10 + digit as usize).min(COUNT_LIMIT));
        chars.next();
    }
    count
}
/// `None` while more keys are needed; `Some(None)` for no motion.
fn motion(key: char, chars: &mut Peekable<Chars>) -> Option<Option<Motion>> {
    Some(Some(match key {
        'h' | 'l' | 'w' | 'b' | 'e' | 'W' | 'B' | 'E' | '0' | '^' | '$' | 'j' | 'k' | 'G' => {
            Motion::Key(key)
        }
        ';' | ',' => Motion::Again(key == ','),
        'g' => match chars.next()? {
            'g' => Motion::Top,
            _ => return Some(None),
        },
        'f' | 'F' | 't' | 'T' => Motion::Find(key, chars.next()?),
        _ => return Some(None),
    }))
}

/// How a motion's range is taken by an operator.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Span {
    Exclusive,
    Inclusive,
    Lines,
}
/// What the caller must do after a command.
#[derive(Debug, PartialEq, Eq)]
pub enum Effect {
    None,
    /// Enter insert mode; true if typing joins the change as one undo step.
    Insert(bool),
    /// `j` or `k` (true for `j`) found no line to move to.
    Edge(bool),
}

#[derive(Default)]
pub struct Editor {
    pub text: String,
    pub cursor: usize,
    undo: Vec<(String, usize)>,
    redo: Vec<(String, usize)>,
    /// Insert-mode typing since the last mode change is one undo step.
    pub grouped: bool,
    /// The last deleted or yanked text, and whether it is whole lines.
    register: (String, bool),
    /// The last `f F t T` and its character, for `;` and `,`.
    last_find: Option<(char, char)>,
}
impl Editor {
    fn change(&mut self, group: bool) {
        if !(group && self.grouped) {
            if self.undo.len() == UNDO_LIMIT {
                self.undo.remove(0);
            }
            self.undo.push((self.text.clone(), self.cursor));
            self.redo.clear();
        }
        self.grouped = group;
    }
    /// Undo, or redo, one change. False if there is none.
    pub fn undo(&mut self, redo: bool) -> bool {
        let (from, to) = if redo {
            (&mut self.redo, &mut self.undo)
        } else {
            (&mut self.undo, &mut self.redo)
        };
        let Some((text, cursor)) = from.pop() else {
            return false;
        };
        let text = std::mem::replace(&mut self.text, text);
        to.push((text, std::mem::replace(&mut self.cursor, cursor)));
        self.grouped = false;
        true
    }
    pub fn set(&mut self, text: String) {
        self.change(false);
        self.cursor = text.len();
        self.text = text;
    }
    /// Empty the prompt. The register and the last find stay, as in vim.
    pub fn clear(&mut self) {
        *self = Self {
            register: std::mem::take(&mut self.register),
            last_find: self.last_find,
            ..Self::default()
        };
    }
    pub fn insert(&mut self, text: &str) -> Result<()> {
        if text.len() > INPUT_LIMIT.saturating_sub(self.text.len()) {
            return Err(Error::new("InputLimit"));
        }
        let text = clean(text);
        self.change(true);
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
        Ok(())
    }
    pub fn delete(&mut self, start: usize, end: usize, group: bool) {
        if start < end {
            self.change(group);
            self.text.drain(start..end);
        }
        self.cursor = start;
    }
    pub fn before(&self, at: usize) -> usize {
        self.text[..at]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i)
    }
    pub fn after(&self, at: usize) -> usize {
        at + self.text[at..].chars().next().map_or(0, char::len_utf8)
    }
    pub fn start(&self, at: usize) -> usize {
        self.text[..at].rfind('\n').map_or(0, |i| i + 1)
    }
    pub fn end(&self, at: usize) -> usize {
        self.text[at..]
            .find('\n')
            .map_or(self.text.len(), |i| at + i)
    }
    /// The first non-blank character of the line.
    fn first(&self, at: usize) -> usize {
        let (start, end) = (self.start(at), self.end(at));
        start
            + self.text[start..end]
                .find(|c: char| !c.is_whitespace())
                .unwrap_or(end - start)
    }
    pub fn left(&mut self) {
        if self.cursor > self.start(self.cursor) {
            self.cursor = self.before(self.cursor);
        }
    }
    fn right(&mut self) {
        if self.cursor < self.end(self.cursor) {
            self.cursor = self.after(self.cursor);
        }
    }
    /// Normal mode rests on a character, never past the end of a line.
    pub fn settle(&mut self) {
        if self.cursor == self.end(self.cursor) && self.cursor > self.start(self.cursor) {
            self.cursor = self.before(self.cursor);
        }
    }
    /// The start of the next word, or the end of the text.
    fn next_word(&self, at: usize, big: bool) -> usize {
        let first = self.text[at..].chars().next().map_or(0, |c| class(c, big));
        let mut in_word = first != 0;
        for (i, ch) in self.text[at..].char_indices() {
            let kind = class(ch, big);
            if in_word && kind == first {
                continue;
            }
            in_word = false;
            if kind != 0 {
                return at + i;
            }
        }
        self.text.len()
    }
    /// The start of this or the previous word.
    pub fn word_back(&self, at: usize, big: bool) -> usize {
        let mut start = at;
        let mut kind = None;
        for (i, ch) in self.text[..at].char_indices().rev() {
            match kind {
                None if class(ch, big) == 0 => {}
                None => kind = Some(class(ch, big)),
                Some(k) if class(ch, big) != k => break,
                Some(_) => {}
            }
            start = i;
        }
        if kind.is_none() { 0 } else { start }
    }
    /// The last character of this or the next word.
    fn word_end(&self, at: usize, big: bool) -> usize {
        let mut end = at;
        let mut kind = None;
        for (i, ch) in self.text[at..].char_indices().skip(1) {
            match kind {
                None if class(ch, big) == 0 => continue,
                None => kind = Some(class(ch, big)),
                Some(k) if class(ch, big) != k => break,
                Some(_) => {}
            }
            end = at + i;
        }
        end
    }
    /// The same column on the line below or above, if there is one.
    pub fn vertical(&self, at: usize, down: bool) -> Option<usize> {
        let column = self.text[self.start(at)..at].chars().count();
        let start = if down {
            let end = self.end(at);
            (end < self.text.len()).then_some(end + 1)?
        } else {
            let start = self.start(at);
            self.start(start.checked_sub(1)?)
        };
        let line = &self.text[start..self.end(start)];
        Some(
            start
                + line
                    .char_indices()
                    .nth(column)
                    .map_or(line.len(), |(i, _)| i),
        )
    }
    /// The start of line `number`, counted from 1 and clamped to the last.
    fn line(&self, number: usize) -> usize {
        let mut at = 0;
        for _ in 1..number {
            match self.text[at..].find('\n') {
                Some(i) => at += i + 1,
                None => break,
            }
        }
        at
    }
    /// The count-th `target` on this line: `f t` forward, `F T` back, `t T`
    /// one short. `again` steps past a match right next to a `t T` stop.
    fn find(&self, kind: char, target: char, count: usize, again: bool) -> Option<usize> {
        let (start, end) = (self.start(self.cursor), self.end(self.cursor));
        let till = matches!(kind, 't' | 'T');
        if matches!(kind, 'f' | 't') {
            let mut from = self.after(self.cursor).min(end);
            if till && again {
                from = self.after(from).min(end);
            }
            let (i, _) = (self.text[from..end].char_indices())
                .filter(|&(_, c)| c == target)
                .nth(count - 1)?;
            Some(if till {
                self.before(from + i)
            } else {
                from + i
            })
        } else {
            let mut to = self.cursor;
            if till && again {
                to = self.before(to).max(start);
            }
            let (i, _) = (self.text[start..to].char_indices().rev())
                .filter(|&(_, c)| c == target)
                .nth(count - 1)?;
            Some(if till {
                self.after(start + i)
            } else {
                start + i
            })
        }
    }
    /// Where a motion lands, or `None` if it cannot move.
    fn target(&mut self, motion: Motion, count: Option<usize>) -> Option<(usize, Span)> {
        let n = count.unwrap_or(1);
        let at = self.cursor;
        let repeat = |step: &dyn Fn(usize) -> usize| (0..n).fold(at, |p, _| step(p));
        let (start, end) = (self.start(at), self.end(at));
        Some(match motion {
            Motion::Key('h') => (
                repeat(&|p| if p > start { self.before(p) } else { p }),
                Span::Exclusive,
            ),
            Motion::Key('l') => (
                repeat(&|p| if p < end { self.after(p) } else { p }),
                Span::Exclusive,
            ),
            Motion::Key(key @ ('w' | 'W')) => {
                (repeat(&|p| self.next_word(p, key == 'W')), Span::Exclusive)
            }
            Motion::Key(key @ ('b' | 'B')) => {
                (repeat(&|p| self.word_back(p, key == 'B')), Span::Exclusive)
            }
            Motion::Key(key @ ('e' | 'E')) => {
                (repeat(&|p| self.word_end(p, key == 'E')), Span::Inclusive)
            }
            Motion::Key('0') => (start, Span::Exclusive),
            Motion::Key('^') => (self.first(at), Span::Exclusive),
            Motion::Key('$') => (end, Span::Exclusive),
            Motion::Key(key @ ('j' | 'k')) => {
                let mut to = self.vertical(at, key == 'j')?;
                for _ in 1..n {
                    match self.vertical(to, key == 'j') {
                        Some(next) => to = next,
                        None => break,
                    }
                }
                (to, Span::Lines)
            }
            Motion::Key('G') => (
                count.map_or(self.start(self.text.len()), |n| self.line(n)),
                Span::Lines,
            ),
            Motion::Top => (self.line(n), Span::Lines),
            Motion::Find(kind, target) => {
                self.last_find = Some((kind, target));
                let span = if matches!(kind, 'f' | 't') {
                    Span::Inclusive
                } else {
                    Span::Exclusive
                };
                (self.find(kind, target, n, false)?, span)
            }
            Motion::Again(reverse) => {
                let (mut kind, target) = self.last_find?;
                if reverse {
                    kind = match kind {
                        'f' => 'F',
                        'F' => 'f',
                        't' => 'T',
                        _ => 't',
                    };
                }
                let span = if matches!(kind, 'f' | 't') {
                    Span::Inclusive
                } else {
                    Span::Exclusive
                };
                (self.find(kind, target, n, true)?, span)
            }
            Motion::Key(_) => return None,
        })
    }
    /// The range of a text object at the cursor.
    fn object(&self, inner: bool, object: char, count: usize) -> Option<(usize, usize)> {
        let (open, close) = match object {
            'w' | 'W' => return self.word_object(inner, object == 'W'),
            '"' | '\'' | '`' => {
                let (start, end) = (self.start(self.cursor), self.end(self.cursor));
                let quotes: Vec<usize> = (self.text[start..end].match_indices(object))
                    .map(|(i, _)| start + i)
                    .collect();
                // Quotes pair up from the line start; take the pair at or after the cursor.
                let (a, b) = (quotes.chunks_exact(2))
                    .map(|pair| (pair[0], pair[1]))
                    .find(|&(_, b)| self.cursor <= b)?;
                return Some(if inner { (a + 1, b) } else { (a, b + 1) });
            }
            '(' | ')' | 'b' => (b'(', b')'),
            '[' | ']' => (b'[', b']'),
            '{' | '}' | 'B' => (b'{', b'}'),
            _ => (b'<', b'>'),
        };
        // Brackets are ASCII, and no multibyte UTF-8 sequence contains ASCII bytes.
        let bytes = self.text.as_bytes();
        let from = self.cursor.min(bytes.len().checked_sub(1)?);
        // Back to the count-th unclosed `open`. A `close` under the cursor
        // belongs to the pair being found.
        let (mut depth, mut left, mut need) = (0, None, count);
        for i in (0..=from).rev() {
            if bytes[i] == close && i != self.cursor {
                depth += 1;
            } else if bytes[i] == open {
                if depth == 0 {
                    need -= 1;
                    if need == 0 {
                        left = Some(i);
                        break;
                    }
                } else {
                    depth -= 1;
                }
            }
        }
        let left = left?;
        depth = 0;
        let mut right = None;
        for (i, &byte) in bytes.iter().enumerate().skip(left + 1) {
            if byte == open {
                depth += 1;
            } else if byte == close {
                if depth == 0 {
                    right = Some(i);
                    break;
                }
                depth -= 1;
            }
        }
        let right = right?;
        Some(if inner {
            (left + 1, right)
        } else {
            (left, right + 1)
        })
    }
    fn word_object(&self, inner: bool, big: bool) -> Option<(usize, usize)> {
        let (line_start, line_end) = (self.start(self.cursor), self.end(self.cursor));
        if line_start == line_end {
            return None;
        }
        let at = self.cursor.min(self.before(line_end));
        let kind = class(self.text[at..].chars().next()?, big);
        let run = |from: usize, forward: bool| {
            let mut to = from;
            if forward {
                for ch in self.text[from..line_end].chars() {
                    if class(ch, big) != kind {
                        break;
                    }
                    to += ch.len_utf8();
                }
            } else {
                for ch in self.text[line_start..from].chars().rev() {
                    if class(ch, big) != kind {
                        break;
                    }
                    to -= ch.len_utf8();
                }
            }
            to
        };
        let (start, end) = (run(at, false), run(at, true));
        if inner {
            return Some((start, end));
        }
        let blank = |c: char| c == ' ' || c == '\t';
        let skip = |from: usize| {
            from + self.text[from..line_end]
                .find(|c: char| !blank(c))
                .unwrap_or(line_end - from)
        };
        if kind == 0 {
            // Around blanks: the blanks and the word after them.
            let word = &self.text[end..line_end];
            let next = word.chars().next().map_or(0, |c| class(c, big));
            let stop = word
                .find(|c: char| class(c, big) != next)
                .map_or(line_end, |i| end + i);
            return Some((start, stop));
        }
        let trailing = skip(end);
        if trailing > end {
            return Some((start, trailing));
        }
        let leading = self.text[line_start..start].trim_end_matches(blank).len() + line_start;
        Some((leading, end))
    }
    /// Delete, change, or yank `start..end`; `lines` widens it to whole lines.
    /// True to enter insert mode.
    fn operate(&mut self, operator: char, mut start: usize, mut end: usize, lines: bool) -> bool {
        if lines {
            (start, end) = (self.start(start), self.end(end));
        } else if start == end {
            return operator == 'c';
        }
        self.register = (self.text[start..end].to_owned(), lines);
        match operator {
            'y' if !lines => self.cursor = start,
            'y' => {}
            'c' => {
                self.change(false);
                self.text.drain(start..end);
                self.cursor = start;
                return true;
            }
            _ if lines => {
                // Take one newline with the lines, if there is one.
                if end < self.text.len() {
                    end += 1;
                } else {
                    start = start.saturating_sub(1);
                }
                self.delete(start, end, false);
                self.cursor = self.first(self.cursor);
            }
            _ => self.delete(start, end, false),
        }
        false
    }
    fn put(&mut self, before: bool, count: usize) -> Result<()> {
        let (text, lines) = &self.register;
        if text.is_empty() && !lines {
            return Ok(());
        }
        if (text.len() + 1).saturating_mul(count) > INPUT_LIMIT - self.text.len() {
            return Err(Error::new("InputLimit"));
        }
        let (body, lines) = if *lines {
            (vec![text.as_str(); count].join("\n"), true)
        } else {
            (text.repeat(count), false)
        };
        self.change(false);
        if lines {
            let at = if before {
                self.start(self.cursor)
            } else {
                self.end(self.cursor)
            };
            let body = if before {
                format!("{body}\n")
            } else {
                format!("\n{body}")
            };
            self.text.insert_str(at, &body);
            self.cursor = self.first(if before { at } else { at + 1 });
        } else {
            let at = if before || self.cursor == self.end(self.cursor) {
                self.cursor
            } else {
                self.after(self.cursor)
            };
            self.text.insert_str(at, &body);
            self.cursor = self.before(at + body.len());
        }
        Ok(())
    }
    /// Replace `count` characters, or none if the line is shorter.
    fn replace(&mut self, ch: char, count: usize) -> Result<()> {
        let end = self.end(self.cursor);
        let mut stop = self.cursor;
        for _ in 0..count {
            if stop == end {
                return Ok(());
            }
            stop = self.after(stop);
        }
        self.swap(stop, ch.to_string().repeat(count))?;
        self.cursor = self.before(self.cursor);
        Ok(())
    }
    /// Swap the case of `count` characters and move past them.
    fn toggle(&mut self, count: usize) -> Result<()> {
        let end = self.end(self.cursor);
        let mut stop = self.cursor;
        for _ in 0..count {
            if stop == end {
                break;
            }
            stop = self.after(stop);
        }
        let mut swapped = String::new();
        for c in self.text[self.cursor..stop].chars() {
            if c.is_uppercase() {
                swapped.extend(c.to_lowercase());
            } else {
                swapped.extend(c.to_uppercase());
            }
        }
        self.swap(stop, swapped)
    }
    /// Replace `cursor..stop` with `with` and move past it.
    fn swap(&mut self, stop: usize, with: String) -> Result<()> {
        if stop == self.cursor {
            return Ok(());
        }
        if self.text.len() - (stop - self.cursor) + with.len() > INPUT_LIMIT {
            return Err(Error::new("InputLimit"));
        }
        self.change(false);
        self.text.replace_range(self.cursor..stop, &with);
        self.cursor += with.len();
        Ok(())
    }
    /// Join `count` lines (at least two) with single spaces.
    fn join(&mut self, count: usize) {
        for index in 0..count.max(2) - 1 {
            let end = self.end(self.cursor);
            if end == self.text.len() {
                break;
            }
            if index == 0 {
                self.change(false);
            }
            let rest = &self.text[end + 1..];
            let next = end + 1 + (rest.len() - rest.trim_start_matches([' ', '\t']).len());
            let space = if next == self.text.len() || self.text[next..].starts_with('\n') {
                ""
            } else {
                " "
            };
            self.text.replace_range(end..next, space);
            self.cursor = end;
        }
    }
    /// Run one normal-mode command.
    pub fn apply(&mut self, command: Command) -> Result<Effect> {
        let count = command.count.unwrap_or(1).max(1);
        match command.act {
            Act::Move(motion) => match self.target(motion, command.count) {
                Some((at, _)) => self.cursor = at,
                None if motion == Motion::Key('j') => return Ok(Effect::Edge(true)),
                None if motion == Motion::Key('k') => return Ok(Effect::Edge(false)),
                None => {}
            },
            Act::Operate(operator, target) => {
                let range = match target {
                    Target::Lines => {
                        let mut end = self.cursor;
                        for _ in 1..count {
                            match self.vertical(end, true) {
                                Some(next) => end = next,
                                None => break,
                            }
                        }
                        Some((self.cursor, end, true))
                    }
                    Target::Object(inner, object) => self
                        .object(inner, object, count)
                        .map(|(s, e)| (s, e, false)),
                    Target::Motion(mut motion) => {
                        let on_word = self.text[self.cursor..]
                            .chars()
                            .next()
                            .is_some_and(|c| !c.is_whitespace());
                        // As in vim, `cw` changes to the end of the word.
                        if operator == 'c' && on_word {
                            motion = match motion {
                                Motion::Key('w') => Motion::Key('e'),
                                Motion::Key('W') => Motion::Key('E'),
                                motion => motion,
                            };
                        }
                        self.target(motion, command.count).map(|(mut at, span)| {
                            // A word motion stops at the end of the line.
                            if matches!(motion, Motion::Key('w' | 'W')) {
                                at = at.min(self.end(self.cursor));
                            }
                            let (start, end) = (self.cursor.min(at), self.cursor.max(at));
                            match span {
                                Span::Inclusive => (start, self.after(end), false),
                                Span::Exclusive => (start, end, false),
                                Span::Lines => (start, end, true),
                            }
                        })
                    }
                };
                if let Some((start, end, lines)) = range
                    && self.operate(operator, start, end, lines)
                {
                    return Ok(Effect::Insert(true));
                }
            }
            Act::Replace(ch) => self.replace(ch, count)?,
            Act::Key(key) => match key {
                'p' | 'P' => self.put(key == 'P', count)?,
                'J' => self.join(count),
                '~' => self.toggle(count)?,
                'u' => {
                    for _ in 0..count {
                        if !self.undo(false) {
                            break;
                        }
                    }
                }
                'i' => return Ok(Effect::Insert(false)),
                'a' => {
                    self.right();
                    return Ok(Effect::Insert(false));
                }
                'I' => {
                    self.cursor = self.first(self.cursor);
                    return Ok(Effect::Insert(false));
                }
                'A' => {
                    self.cursor = self.end(self.cursor);
                    return Ok(Effect::Insert(false));
                }
                'o' | 'O' if self.text.len() < INPUT_LIMIT => {
                    self.change(false);
                    let at = if key == 'o' {
                        self.end(self.cursor)
                    } else {
                        self.start(self.cursor)
                    };
                    self.text.insert(at, '\n');
                    self.cursor = if key == 'o' { at + 1 } else { at };
                    return Ok(Effect::Insert(true));
                }
                _ => {}
            },
        }
        Ok(Effect::None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run normal-mode keys on `text` with the cursor at `|`. Returns the
    /// text with `|` at the cursor, and whether insert mode was entered.
    fn run(text: &str, keys: &str) -> (String, bool) {
        let mut editor = Editor {
            cursor: text.find('|').unwrap(),
            text: text.replacen('|', "", 1),
            ..Editor::default()
        };
        let mut pending = String::new();
        let mut inserted = false;
        for key in keys.chars() {
            pending.push(key);
            match parse(&pending) {
                Parsed::Pending => continue,
                Parsed::Invalid => {}
                Parsed::Done(command) => {
                    inserted |= matches!(editor.apply(command).unwrap(), Effect::Insert(_));
                    editor.settle();
                }
            }
            pending.clear();
        }
        let mut shown = editor.text.clone();
        shown.insert(editor.cursor, '|');
        (shown, inserted)
    }
    fn text(text: &str, keys: &str) -> String {
        run(text, keys).0
    }

    #[test]
    fn parses_counts_operators_and_objects() {
        let done = |keys| match parse(keys) {
            Parsed::Done(command) => Some((command.count, command.act)),
            _ => None,
        };
        let pending = |keys| matches!(parse(keys), Parsed::Pending);
        assert_eq!(done("w"), Some((None, Act::Move(Motion::Key('w')))));
        assert_eq!(done("0"), Some((None, Act::Move(Motion::Key('0')))));
        assert_eq!(done("10l"), Some((Some(10), Act::Move(Motion::Key('l')))));
        assert_eq!(
            done("2d3w"),
            Some((Some(6), Act::Operate('d', Target::Motion(Motion::Key('w')))))
        );
        assert_eq!(
            done("ci("),
            Some((None, Act::Operate('c', Target::Object(true, '('))))
        );
        assert_eq!(done("yy"), Some((None, Act::Operate('y', Target::Lines))));
        assert_eq!(
            done("dfx"),
            Some((
                None,
                Act::Operate('d', Target::Motion(Motion::Find('f', 'x')))
            ))
        );
        assert_eq!(done("99999999x").unwrap().0, Some(COUNT_LIMIT));
        for keys in ["", "2", "d", "d2", "di", "f", "g", "dg", "r"] {
            assert!(pending(keys), "{keys}");
        }
        for keys in ["q", "dq", "diq", "gq", "dy"] {
            assert!(matches!(parse(keys), Parsed::Invalid), "{keys}");
        }
    }

    #[test]
    fn motions() {
        assert_eq!(text("|one two.three", "w"), "one |two.three");
        assert_eq!(text("|one two.three", "2w"), "one two|.three");
        assert_eq!(text("|one two.three", "W"), "one |two.three");
        assert_eq!(text("|one two.three x", "2W"), "one two.three |x");
        assert_eq!(text("one two.thre|e", "B"), "one |two.three");
        assert_eq!(text("|one two", "e"), "on|e two");
        assert_eq!(text("  one tw|o", "^"), "  |one two");
        assert_eq!(text("|a,b,c,d", "2f,"), "a,b|,c,d");
        assert_eq!(text("|a,b,c,d", "t,;"), "a,|b,c,d");
        assert_eq!(text("|a,b,c,d", "f,;;,"), "a,b|,c,d");
        assert_eq!(text("a,b,c,|d", "F,"), "a,b,c|,d");
        assert_eq!(text("a,b,c,|d", "T,"), "a,b,c,|d");
        assert_eq!(text("|a,b", "fz"), "|a,b", "a missing target stays");
        assert_eq!(text("one\ntw|o\nthree", "gg"), "|one\ntwo\nthree");
        assert_eq!(text("|one\ntwo\nthree", "G"), "one\ntwo\n|three");
        assert_eq!(text("|one\ntwo\nthree", "2G"), "one\n|two\nthree");
        assert_eq!(text("|one\ntwo\nthree", "2j"), "one\ntwo\n|three");
    }

    #[test]
    fn operators_counts_and_objects() {
        assert_eq!(text("|one two three", "dw"), "|two three");
        assert_eq!(text("|one two three", "2dw"), "|three");
        assert_eq!(
            text("|one two\nthree", "3dw"),
            "|\nthree",
            "dw stops at the line end"
        );
        assert_eq!(run("|one two", "cw"), ("| two".into(), true));
        assert_eq!(text("a (b [c|] d) e", "di("), "a (|) e");
        assert_eq!(text("a (b [c|] d) e", "di["), "a (b [|] d) e");
        assert_eq!(text("a (b [c|] d) e", "da("), "a | e");
        assert_eq!(text("f(|a, (b))", "dib"), "f(|)");
        assert_eq!(text("f(a, (b|))", "d2i("), "f(|)");
        assert_eq!(text("x \"a|b\" 'c'", "di\""), "x \"|\" 'c'");
        assert_eq!(text("|x \"ab\"", "da\""), "x| ");
        assert_eq!(text("one tw|o three", "diw"), "one | three");
        assert_eq!(text("one tw|o three", "daw"), "one |three");
        assert_eq!(
            text("one tw|o", "daw"),
            "on|e",
            "no trailing blank takes the leading one"
        );
        assert_eq!(text("one\ntw|o\nthree", "dd"), "one\n|three");
        assert_eq!(text("one\ntwo\nthre|e", "dd"), "one\n|two");
        assert_eq!(text("|one\ntwo\nthree", "2dd"), "|three");
        assert_eq!(text("one\nt|wo\nthree", "dj"), "|one");
        assert_eq!(text("a|bcd", "2x"), "a|d");
        assert_eq!(text("abc|d", "X"), "ab|d");
        assert_eq!(text("ab|cd", "D"), "a|b");
        assert_eq!(text("a|bc", "dfc"), "|a");
        assert_eq!(text("a|bc", "rx"), "a|xc");
        assert_eq!(text("a|bc", "3rx"), "a|bc", "r needs enough characters");
        assert_eq!(text("|aBc", "2~"), "Ab|c");
        assert_eq!(text("|one\n  two\nthree", "3J"), "one two| three");
    }

    #[test]
    fn registers_undo_and_redo() {
        assert_eq!(text("|one two", "dwP"), "one| two");
        assert_eq!(text("|one two", "yeP"), "on|eone two");
        assert_eq!(text("|ab", "x2p"), "ba|a");
        assert_eq!(text("|one\ntwo", "yyjp"), "one\ntwo\n|one");
        assert_eq!(text("one\n|two", "ddP"), "|two\none");
        assert_eq!(text("|a b c", "dwdwuu"), "|a b c");
        let mut editor = Editor {
            text: "abc".into(),
            ..Editor::default()
        };
        let mut apply = |keys| match parse(keys) {
            Parsed::Done(command) => editor.apply(command).unwrap(),
            _ => panic!("{keys}"),
        };
        apply("x");
        apply("x");
        apply("2u");
        assert!(editor.undo(true) && editor.undo(true));
        assert!(!editor.undo(true));
        assert_eq!(editor.text, "c");
        editor.clear();
        assert_eq!(
            editor.register,
            ("b".into(), false),
            "clear keeps the register"
        );
    }

    #[test]
    fn edits_are_bounded() {
        let mut editor = Editor::default();
        for _ in 0..40 {
            editor.insert("x").unwrap();
            editor.grouped = false;
        }
        assert_eq!(
            (0..40).take_while(|_| editor.undo(false)).count(),
            UNDO_LIMIT
        );
        editor.text = "x".repeat(INPUT_LIMIT / 2);
        editor.register = ("y".repeat(1000), false);
        let error = editor.apply(Command {
            count: Some(COUNT_LIMIT),
            act: Act::Key('p'),
        });
        assert_eq!(error.unwrap_err().name(), "InputLimit");
        assert_eq!(editor.text.len(), INPUT_LIMIT / 2);
        editor.text = "ab".repeat(INPUT_LIMIT / 2);
        let error = editor.apply(Command {
            count: Some(2),
            act: Act::Replace('€'),
        });
        assert_eq!(error.unwrap_err().name(), "InputLimit");
    }
}
