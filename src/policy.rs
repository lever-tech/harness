//! Command rules: word prefixes from the configuration. lh decides only what
//! it can read; anything else asks. This gate is not a sandbox.
use crate::{
    conversation::{self, Skip},
    error::{Error, Result},
    text,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Allow,
    Ask,
    Deny,
}
/// A per-call human decision, never a reusable policy grant.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Approval {
    AllowOnce,
    Deny,
    Cancelled,
}

/// Shared by execution and transcript validation. Approval cannot override deny.
pub fn skip_reason(action: Option<Action>, approval: Option<Approval>) -> Result<Option<Skip>> {
    match (action, approval) {
        (Some(Action::Allow), None) | (Some(Action::Ask), Some(Approval::AllowOnce)) => Ok(None),
        (Some(Action::Deny), None) => Ok(Some(Skip::Denied)),
        (Some(Action::Ask), Some(Approval::Deny)) => Ok(Some(Skip::Declined)),
        (None, None) | (Some(Action::Ask), Some(Approval::Cancelled)) => Ok(Some(Skip::NotRun)),
        (Some(Action::Ask), None) => Ok(Some(Skip::ApprovalRequired)),
        _ => Err(Error::new("InvalidApproval")),
    }
}

/// The words a command must start with, such as `git status`: one plain part.
/// `*` is no words: it matches every command, read or not.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "String")]
pub struct Rule(Vec<String>);
impl TryFrom<String> for Rule {
    type Error = Error;
    fn try_from(text: String) -> Result<Self> {
        if text.trim() == "*" {
            return Ok(Self(Vec::new()));
        }
        match parts(&text) {
            (mut parts, true) if parts.len() == 1 => Ok(Self(parts.remove(0))),
            _ => Err(Error::new("InvalidRule")),
        }
    }
}

/// Deny when any part lh can read starts with a deny rule; allow when the
/// whole command is plain and every part starts with an allow rule; else ask.
/// A `*` rule decides every command.
pub fn evaluate(command: &str, allow: &[Rule], deny: &[Rule]) -> Result<Action> {
    if !text::valid(command, conversation::COMMAND_LIMIT) {
        return Err(Error::new("InvalidCommand"));
    }
    let (parts, plain) = parts(command);
    let every = |rules: &[Rule]| rules.iter().any(|r| r.0.is_empty());
    let any = |rules: &[Rule], part: &Vec<String>| rules.iter().any(|r| part.starts_with(&r.0));
    Ok(if every(deny) || parts.iter().any(|part| any(deny, part)) {
        Action::Deny
    } else if every(allow)
        || (plain && !parts.is_empty() && parts.iter().all(|part| any(allow, part)))
    {
        Action::Allow
    } else {
        Action::Ask
    })
}

/// The command's parts, split at `&&`, `||`, `;`, `|` and newline, each as
/// its words, and whether it is plain: only words, single quotes, double
/// quotes holding no `$`, backtick or backslash, and those operators, with no
/// `VAR=` prefix. Past the first thing that is not plain, nothing is read: the
/// parts are the whole words before it.
pub fn parts(command: &str) -> (Vec<Vec<String>>, bool) {
    let mut parts = vec![Vec::new()];
    let mut word: Option<String> = None;
    let mut chars = command.chars().peekable();
    let end = |parts: &mut Vec<Vec<String>>, word: &mut Option<String>| {
        parts.last_mut().unwrap().extend(word.take());
    };
    let plain = loop {
        let Some(c) = chars.next() else {
            end(&mut parts, &mut word);
            break true;
        };
        match c {
            ' ' | '\t' => end(&mut parts, &mut word),
            '&' if chars.next_if_eq(&'&').is_none() => break false,
            '\n' | ';' | '|' | '&' => {
                if c == '|' {
                    chars.next_if_eq(&'|');
                }
                end(&mut parts, &mut word);
                parts.push(Vec::new());
            }
            '\'' | '"' => {
                let quoted = word.get_or_insert_default();
                let closed = loop {
                    match chars.next() {
                        Some(next) if next == c => break true,
                        Some('$' | '`') if c == '"' => break false,
                        None | Some('\\') => break false,
                        Some(next) => quoted.push(next),
                    }
                };
                if !closed {
                    break false;
                }
            }
            '#' if word.is_none() => break false,
            '$' | '`' | '\\' | '<' | '>' | '(' | ')' | '{' | '}' => break false,
            c => word.get_or_insert_default().push(c),
        }
    };
    parts.retain(|part| !part.is_empty());
    let assigns = parts.iter().any(|part| part[0].contains('='));
    (parts, plain && !assigns)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Rng, fuzz};
    #[test]
    fn approval_is_per_call_and_only_resolves_ask() {
        assert_eq!(
            skip_reason(Some(Action::Ask), Some(Approval::AllowOnce)).unwrap(),
            None
        );
        assert_eq!(
            skip_reason(Some(Action::Ask), Some(Approval::Deny)).unwrap(),
            Some(Skip::Declined)
        );
        assert_eq!(
            skip_reason(Some(Action::Ask), Some(Approval::Cancelled)).unwrap(),
            Some(Skip::NotRun)
        );
        assert_eq!(
            skip_reason(Some(Action::Ask), None).unwrap(),
            Some(Skip::ApprovalRequired)
        );
        for action in [None, Some(Action::Allow), Some(Action::Deny)] {
            for approval in [Approval::AllowOnce, Approval::Deny, Approval::Cancelled] {
                assert_eq!(
                    skip_reason(action, Some(approval)).unwrap_err().name(),
                    "InvalidApproval"
                );
            }
        }
    }

    fn rules(texts: &[&str]) -> Vec<Rule> {
        texts
            .iter()
            .map(|t| Rule::try_from(t.to_string()).unwrap())
            .collect()
    }
    #[test]
    fn rules_are_one_plain_part() {
        assert_eq!(rules(&[" 'my tool'  x "])[0].0, ["my tool", "x"]);
        for bad in ["", " ", "ls; rm", "ls $x", "a=1 ls", "ls &", "'ls"] {
            assert!(Rule::try_from(bad.to_string()).is_err(), "{bad:?}");
        }
    }
    #[test]
    fn tricky_commands() {
        let allow = rules(&["ls", "git status", "cargo test"]);
        let deny = rules(&["git push", "rm"]);
        let cases = [
            ("ls", Action::Allow),
            ("ls -la 'a b' \"c d\"", Action::Allow),
            ("'ls' src", Action::Allow),
            ("git status --short | cargo test\nls;; ls", Action::Allow),
            ("git statusx", Action::Ask),
            ("git", Action::Ask),
            ("  ", Action::Ask),
            ("ls; rm -rf x", Action::Deny),
            ("ls && git push origin", Action::Deny),
            ("ls || rm x", Action::Deny),
            ("ls $(rm x)", Action::Ask),
            ("echo $(git push)", Action::Ask),
            ("ls `rm x`", Action::Ask),
            ("ls \"$HOME\"", Action::Ask),
            ("ls > f", Action::Ask),
            ("ls 2>&1", Action::Ask),
            ("ls < f", Action::Ask),
            ("a=1 ls", Action::Ask),
            ("ls &", Action::Ask),
            ("ls & rm x", Action::Ask),
            ("ls |& rm x", Action::Ask),
            ("ls #x", Action::Ask),
            ("ls 'x#y' a#b", Action::Allow),
            ("ls 'open", Action::Ask),
            ("ls 'a\\' b", Action::Ask),
            ("ls\\\nrm", Action::Ask),
            ("(ls)", Action::Ask),
            ("{ ls; }", Action::Ask),
            ("cat <<EOF\nrm x\nEOF", Action::Ask),
            ("rm -rf / > /dev/null", Action::Deny),
            ("git push $(x)", Action::Deny),
        ];
        for (command, action) in cases {
            assert_eq!(
                evaluate(command, &allow, &deny).unwrap(),
                action,
                "{command:?}"
            );
        }
        assert_eq!(
            evaluate("", &allow, &deny).unwrap_err().name(),
            "InvalidCommand"
        );
        // `*` decides what lh cannot read; deny still wins.
        let all = rules(&[" * "]);
        for (command, action) in [("ls $(x) > f", Action::Allow), ("git push", Action::Deny)] {
            assert_eq!(
                evaluate(command, &all, &deny).unwrap(),
                action,
                "{command:?}"
            );
        }
        assert_eq!(evaluate("ls", &allow, &all).unwrap(), Action::Deny);
        assert_eq!(evaluate("$x", &allow, &all).unwrap(), Action::Deny);
    }

    /// One word as the shell reads it, and how it may be written.
    fn word(rng: &mut Rng) -> (String, String) {
        let (mut text, mut value) = (String::new(), String::new());
        for _ in 0..rng.range(1..=3) {
            let (quote, chars): (&str, &[char]) = match rng.below(3) {
                0 => (
                    "",
                    &[
                        'a', 'z', '0', '-', '_', '.', '/', '=', '*', '~', '%', ':', '@', 'é',
                    ],
                ),
                1 => (
                    "'",
                    &[
                        'a', ' ', '$', ';', '|', '&', '#', '"', '\n', '(', '>', '`', '\t',
                    ],
                ),
                _ => (
                    "\"",
                    &[
                        'a', ' ', ';', '|', '&', '#', '\'', '\n', '(', '>', '{', '\t',
                    ],
                ),
            };
            let count = rng.range(usize::from(quote.is_empty())..=4);
            let chars: String = (0..count).map(|_| *rng.pick(chars)).collect();
            text.extend([quote, chars.as_str(), quote]);
            value.push_str(&chars);
        }
        (text, value)
    }
    /// Each is not plain at its start, or ends the word it starts.
    const BAD: [&str; 15] = [
        "$x", "`x`", "\\x", ">f", "<f", "2>&1", "(", ")", "{", "}", "& x", "#c", "\"$x\"", "'open",
        "a\\'b",
    ];
    #[test]
    fn the_lexer_reads_what_the_shell_would() {
        fuzz(2000, |rng| {
            let mut expected: Vec<Vec<String>> = Vec::new();
            let (mut text, mut plain) = (String::new(), true);
            // Where something not plain goes in, as (part, word).
            let bad = rng.chance(50).then(|| (rng.below(4), rng.below(4)));
            'parts: for at in 0..rng.range(1..=4) {
                if at > 0 {
                    text.push_str(rng.pick(&[";", " && ", "||", " | ", "\n", " ;\t"]));
                }
                let mut part = Vec::new();
                for index in 0..rng.range(1..=4) {
                    if index > 0 {
                        text.push_str(rng.pick(&[" ", "\t", "  "]));
                    }
                    if bad == Some((at, index)) {
                        text.push_str(rng.pick(&BAD));
                        text.push_str(" ls;ls");
                        plain = false;
                        expected.extend((!part.is_empty()).then_some(part));
                        break 'parts;
                    }
                    let (written, value) = word(rng);
                    text.push_str(&written);
                    if index == 0 && value.contains('=') {
                        plain = false;
                    }
                    part.push(value);
                }
                expected.push(part);
            }
            assert_eq!(parts(&text), (expected, plain), "{text:?}");
        });
    }
}
