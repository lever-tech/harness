//! The command line's grammar: a usage line is also the parser's input, so
//! help and validation read one text.
use super::SPECS;
use lh_core::error::{Error, Fact, Result};
use std::{collections::BTreeMap, io::Write};

pub(super) type Spec = (&'static str, &'static str, &'static str, Handler);
pub(super) type Handler = fn(&Invocation<'_>, &mut dyn Write) -> Result<u8>;

/// One group of a usage line: whether it is required, whether its option may
/// be given again, then each option's name and its value metavar, if any.
pub(super) type Group<'a> = (bool, bool, Vec<(&'a str, Option<&'a str>)>);

/// A usage line's groups, in the order written.
pub(super) fn groups(usage: &str) -> Vec<Group<'_>> {
    let (mut groups, mut inside) = (Vec::new(), false);
    let mut tokens = usage.split(' ').peekable();
    while let Some(token) = tokens.next() {
        // `...` after a group: its option may be written once per value.
        let (token, repeated) = match token.strip_suffix("...") {
            Some(token) => (token, true),
            None => (token, false),
        };
        let word = token.trim_start_matches(['[', '(']);
        let bare = word.trim_end_matches([']', ')']);
        let (opened, closed) = (word.len() < token.len(), bare.len() < word.len());
        if !inside && (opened || bare.starts_with("--")) {
            groups.push((!token.starts_with('['), false, Vec::new()));
        }
        if repeated && let Some((_, repeats, _)) = groups.last_mut() {
            *repeats = true;
        }
        if let (Some(name), Some((_, _, options))) = (bare.strip_prefix("--"), groups.last_mut()) {
            let value = if closed {
                None
            } else {
                tokens.peek().and_then(|next| metavar(next))
            };
            options.push((name, value));
        }
        inside = (inside || opened) && !closed;
    }
    groups
}

/// The metavar an option's next word names: capitals, `A|B`, or a value
/// written with its own brackets, as `[NAME=]VALUE`, before any `...`.
fn metavar(next: &str) -> Option<&str> {
    let next = next.strip_suffix("...").unwrap_or(next);
    let next = next.trim_end_matches([']', ')']);
    // Bracketed, and not another option: what stands in the brackets is a
    // value's own form.
    if let Some(inner) = next.strip_prefix('[') {
        return (!inner.starts_with("--")).then_some(next);
    }
    // One `|` on its own separates the options of a union, and each option
    // takes no value: what `|` does between words is name a value's forms,
    // as `ID|new` or `DATE|Nd|Nh`.
    if next.contains('|') {
        return (next != "|").then_some(next);
    }
    let caps = !next.is_empty() && next.bytes().all(|b| b.is_ascii_uppercase());

    caps.then_some(next)
}

/// Whether a metavar names a session id (or `new`), which must satisfy `valid_id`.
fn is_session_id(meta: &str) -> bool {
    matches!(meta, "SESSION" | "ID" | "ID|new")
}

/// Whether `id` is a syntactically valid session identifier on the command line.
fn valid_session_id(id: &str) -> bool {
    lh_host::session::id::valid_id(id) && !id.starts_with("~/")
}

/// A usage line's values that follow no option: what each is called, whether
/// it is required, and whether a `...` after it lets it be written many times.
pub(super) fn positionals(usage: &str) -> Vec<(&str, bool, bool)> {
    let mut found = Vec::new();
    let mut inside = false;
    let mut after_bare_option = false;

    for token in usage.split(' ') {
        let trimmed = token.strip_suffix("...").unwrap_or(token);
        let word = trimmed.trim_start_matches(['[', '(']);
        let bare = word.trim_end_matches([']', ')']);
        let (opened, closed) = (word.len() < trimmed.len(), bare.len() < word.len());

        let is_opt = bare.starts_with("--");
        if is_opt {
            inside = (inside || opened) && !closed;
            after_bare_option = !opened && !closed;
            continue;
        }

        let is_meta = bare == "ID|new"
            || (!bare.is_empty() && bare.bytes().all(|b| b.is_ascii_uppercase() || b == b'|'));
        if !inside && !after_bare_option && is_meta {
            let repeats = trimmed.len() < token.len();

            found.push((bare, !trimmed.starts_with('['), repeats));
        }

        inside = (inside || opened) && !closed;
        after_bare_option = false;
    }

    found
}

/// The last value of a usage line, when its `...` lets it be written many
/// times: what the values past the ones it names are called.
fn many<'a>(positionals: &[(&'a str, bool, bool)]) -> Option<(&'a str, bool)> {
    positionals
        .last()
        .filter(|(_, _, repeats)| *repeats)
        .map(|(meta, required, _)| (*meta, *required))
}

pub(super) struct Invocation<'a> {
    pub(super) spec: &'static Spec,
    /// Each option's values, in the order written: one, unless the grammar
    /// lets it repeat.
    options: BTreeMap<&'a str, Vec<&'a str>>,
    pub(super) values: Vec<&'a str>,
}

impl<'a> Invocation<'a> {
    pub(super) fn get(&self, key: &str) -> Option<&'a str> {
        self.all(key).first().copied()
    }
    /// Every value of `key`, in the order written, for one that repeats.
    pub(super) fn all(&self, key: &str) -> &[&'a str] {
        self.options.get(key).map_or(&[], Vec::as_slice)
    }
    pub(super) fn has(&self, key: &str) -> bool {
        self.options.contains_key(key)
    }
    /// Reject the exact option/group or session id that failed, with its
    /// command's usage.
    fn validate(&self, groups: &[Group], positionals: &[(&str, bool, bool)]) -> Result<()> {
        for (required, _, options) in groups {
            let count = options.iter().filter(|option| self.has(option.0)).count();
            if count > 1 || (*required && count == 0) {
                let names = options
                    .iter()
                    .map(|(name, _)| format!("--{name}"))
                    .collect::<Vec<_>>()
                    .join(" | ");
                return Err(invalid(&names, Some(self.spec)));
            }
            for (name, meta) in options {
                if meta.is_some_and(is_session_id) {
                    for id in self.all(name) {
                        if !valid_session_id(id) {
                            return Err(invalid(&format!("--{name} {id}"), Some(self.spec)));
                        }
                    }
                }
            }
        }
        for (index, value) in self.values.iter().enumerate() {
            let meta = positionals.get(index).map(|(meta, ..)| *meta);
            let meta = meta.or_else(|| many(positionals).map(|(meta, _)| meta));
            if meta.is_some_and(is_session_id) && !valid_session_id(value) {
                return Err(invalid(value, Some(self.spec)));
            }
        }
        Ok(())
    }
}

pub(super) fn invalid(argument: &str, spec: Option<&Spec>) -> Error {
    let usage = spec.map_or_else(
        || "lh [COMMAND] [OPTIONS]; lh --help".to_owned(),
        |(words, usage, ..)| written(words, usage),
    );
    Error::new(Error::INVALID_INVOCATION)
        .with(Fact::Detail("argument", argument.into()))
        .with(Fact::Detail("usage", usage))
}

/// How a command is written: its words, where it has any, then what may
/// follow them.
fn written(words: &str, usage: &str) -> String {
    let parts = ["lh", words, usage];
    let said: Vec<&str> = parts.into_iter().filter(|part| !part.is_empty()).collect();

    said.join(" ")
}

/// Every command whose words start with `prefix` followed by a space.
pub(super) fn family(prefix: &str) -> Vec<&'static Spec> {
    if prefix.is_empty() {
        return Vec::new();
    }
    SPECS
        .iter()
        .filter(|(words, ..)| {
            words
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(' '))
        })
        .collect()
}

/// No command begins as `args` do. Where their first word begins some, the
/// usage names what may follow it.
fn unknown(args: &[String]) -> Error {
    let first = args.first().map_or("", String::as_str);
    let members = family(first);

    if members.is_empty() {
        return invalid(first, None);
    }

    let follow: Vec<&str> = members
        .iter()
        .filter_map(|(words, ..)| words.strip_prefix(first)?.strip_prefix(' '))
        .collect();
    let said: Vec<&str> = args.iter().take(2).map(String::as_str).collect();

    Error::new(Error::INVALID_INVOCATION)
        .with(Fact::Detail("argument", said.join(" ")))
        .with(Fact::Detail(
            "usage",
            format!("lh {first} {}", follow.join(" | ")),
        ))
}

/// A command met after options, where the options alone open the UI: it
/// is told that it comes first, with what may follow it.
fn late(arg: &str) -> Option<Error> {
    let exact = SPECS
        .iter()
        .find(|(words, ..)| !arg.is_empty() && *words == arg);
    let members = family(arg);

    let usage = if let Some((words, usage, ..)) = exact {
        written(words, usage)
    } else {
        match members.as_slice() {
            [] => return None,
            [(words, usage, ..)] => written(words, usage),
            _ => {
                let follow: Vec<&str> = members
                    .iter()
                    .filter_map(|(words, ..)| words.strip_prefix(arg)?.strip_prefix(' '))
                    .collect();

                format!("lh {arg} {}", follow.join(" | "))
            }
        }
    };
    let error = Error::new(Error::INVALID_INVOCATION)
        .with(Fact::Detail("argument", arg.into()))
        .with(Fact::Reason("a command comes before its options".into()))
        .with(Fact::Detail("usage", usage));

    Some(error)
}

/// The command whose words start `args`. Bare options open the UI.
pub(super) fn spec(args: &[String]) -> Option<&'static Spec> {
    let given = |words: &str| {
        let count = words.split(' ').count();
        !words.is_empty()
            && words
                .split(' ')
                .eq(args.iter().take(count).map(String::as_str))
    };
    let bare = args.first().is_none_or(|arg| arg.starts_with("--"));
    (SPECS.iter().find(|(words, ..)| given(words))).or(bare.then_some(&SPECS[0]))
}

pub(super) fn parse(args: &[String]) -> Result<Invocation<'_>> {
    // Sixteen `--shell NAME TARGET` pairs, the command, and what names it.
    if args.len() > 64 {
        return Err(invalid("too many arguments (maximum 64)", spec(args)));
    }
    let spec = spec(args).ok_or_else(|| unknown(args))?;
    let mut rest = &args[spec.0.split_whitespace().count()..];
    let mut invocation = Invocation {
        spec,
        options: BTreeMap::new(),
        values: Vec::new(),
    };
    let groups = groups(spec.1);
    let options = groups.iter().flat_map(|(_, _, options)| options);
    let mut repeated: Vec<&str> = Vec::new();
    for (_, repeats, of) in &groups {
        if *repeats {
            repeated.extend(of.iter().map(|(name, _)| *name));
        }
    }
    let positionals = positionals(spec.1);
    let mut ended = false;
    while let Some((arg, tail)) = rest.split_first() {
        // `--` ends the options: a value after it may start with `--`.
        if arg == "--" && !ended && !positionals.is_empty() {
            ended = true;
            rest = tail;
            continue;
        }
        if ended || !arg.starts_with("--") {
            if invocation.values.len() >= positionals.len() && many(&positionals).is_none() {
                let late = spec.0.is_empty().then(|| late(arg)).flatten();

                return Err(late.unwrap_or_else(|| invalid(arg, Some(spec))));
            }
            invocation.values.push(arg);
            rest = tail;
            continue;
        }
        let body = arg.strip_prefix("--").expect("checked above");
        let (raw_name, inline) = match body.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (body, None),
        };
        let &(name, meta) = options
            .clone()
            .find(|option| option.0 == raw_name)
            .ok_or_else(|| invalid(arg, Some(spec)))?;
        let (value, tail) = match (meta, inline) {
            // An option taking no value rejects `=`.
            (None, Some(_)) => return Err(invalid(arg, Some(spec))),
            (None, None) => ("", tail),
            // A free-text option keeps its inline text as written, even empty
            // or starting with `--`: `--prompt=-- continue` is a prompt.
            (Some("TEXT"), Some(value)) => (value, tail),
            // Other options with `=` require a non-empty value.
            (Some(_), Some(value)) if !value.is_empty() => (value, tail),
            (Some(_), Some(_)) => return Err(invalid(arg, Some(spec))),
            // A free-text option takes the next word as it is, even one that
            // begins with `--`: `--prompt "-- continue"` is a prompt.
            (Some("TEXT"), None) => match tail.split_first() {
                Some((value, tail)) => (value.as_str(), tail),
                None => return Err(invalid(arg, Some(spec))),
            },
            // Every other value is a word: not an option written after it,
            // and not nothing.
            (Some(_), None) => match tail.split_first() {
                Some((value, tail)) if !value.is_empty() && !value.starts_with("--") => {
                    (value.as_str(), tail)
                }
                _ => return Err(invalid(arg, Some(spec))),
            },
        };
        let values = invocation.options.entry(name).or_default();
        if !values.is_empty() && !repeated.contains(&name) {
            return Err(invalid(arg, Some(spec)));
        }
        values.push(value);
        rest = tail;
    }
    let required = positionals
        .iter()
        .filter(|(_, required, _)| *required)
        .count();
    invocation.validate(&groups, &positionals)?;
    if invocation.values.len() < required {
        return Err(invalid(positionals[invocation.values.len()].0, Some(spec)));
    }
    Ok(invocation)
}
