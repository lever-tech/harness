//! The `/` commands: their help, which is also their grammar, parsing, and
//! the question a costly one is asked before it runs.
use crate::error::{Error, Fact, Result};
use std::collections::BTreeMap;

/// One public choice: hosts provide facts; the portable picker filters,
/// selects and presents them. No host path, execution permission or secret.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Choice {
    pub value: String,
    pub label: String,
    pub detail: String,
    pub current: bool,
    pub running: bool,
    pub done: bool,
    /// How deep in a tree it stands: a child session is one under its
    /// parent, and the picker folds it there.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub depth: usize,
}
fn is_zero(depth: &usize) -> bool {
    *depth == 0
}

/// The keys, then the `/` commands. Each line is one key or group of them and
/// what it does, or one command: its name, then its argument, bracketed when
/// optional: `N` a number, `TEXT` the rest of the line, `A|B` a word of
/// either kind. Two spaces part the name from what it does, so both halves
/// read as columns.
pub const HELP: &str = "\
keys
enter  send; while a turn runs, queue for its next pause
enter (empty prompt)  interrupt and send every queued message
shift-enter, alt-enter, ctrl-j  add a line
esc  close a list; twice: cancel a turn, then clear the prompt
ctrl-g  edit the whole conversation in $VISUAL or $EDITOR
ctrl-c  cancel the turn; else clear the prompt, which up brings back; else exit
ctrl-d  exit
up, down  move between lines, then through sent prompts
pgup, pgdn, shift-up, shift-down, wheel  read the transcript further back or nearer the newest row
ctrl-down  return to the newest row
alt-up, alt-down  scroll the prompt when it holds more lines than fit
ctrl-left, ctrl-right  step through the sessions that run or wait
ctrl-p  in a list, move up; else open every command over what is typed
ctrl-n  in a list, move down
left, right, home, end, backspace, delete  move and edit
ctrl-w, ctrl-u  delete a word, or to the line's start
ctrl-a, ctrl-e  jump to the line's start or end
typing /  list the commands, filtered as you type
tab  complete a / command or $ mount entry, or list them
in a list  typing filters, up and down move, enter picks, tab fills in, esc closes
left, right  in the session list, fold or unfold a session's children
commands
/new [TEXT]  start a new session, named TEXT
/name [TEXT]  name this session, or clear the name
/profile [TEXT]  switch profile, or pick one
/effort [VALUE]  set reasoning effort, or pick one
/shell [TEXT]  set the shell this session's commands run through, one word per line; alone, put it in the prompt to edit
/session [TEXT]  open a session by id, name, or profile, or pick one
/rewind [N]  drop the last N prompts and edit the first, or pick how many
/archive  hide this session, and its child sessions, then start a new one; their files stay
/delete  delete this session, and its child sessions, then start a new one; their files are gone
/compact [TEXT]  summarize without tools, drop older messages, and stop unless more work is queued; TEXT replaces the compaction prompt
/cache  show cache warming status, economics, and refresh accounting
/transcript  read the retained transcript in a pager
/help  show the keys and the commands
/q  quit";

/// The names a config gives the commands: each alias, and the command it
/// runs. An alias names no command of its own, so a typed line has one
/// meaning, and the help keeps the command it stands for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Aliases(BTreeMap<String, &'static str>);
impl Aliases {
    /// The aliases a config names, each checked against the commands HELP
    /// lists: a name that starts with a letter or a digit and holds letters,
    /// digits, `-` and `_`, and a command that exists.
    pub fn new(names: &BTreeMap<String, String>) -> Result<Self> {
        let mut aliases = BTreeMap::new();
        for (alias, command) in names {
            let invalid =
                || Error::new("InvalidAlias").with(Fact::Detail("command", alias.clone()));
            let known = (alias.chars().count() <= 32
                && alias
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
                && alias
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphanumeric())
                && !(usages()).any(|(name, _)| name == alias))
            .then_some(alias)
            .ok_or_else(invalid)?;
            let target = (usages())
                .find(|(name, _)| name == command)
                .ok_or_else(invalid)?
                .0;
            aliases.insert(known.clone(), target);
        }
        Ok(Self(aliases))
    }
    /// The command `name` runs, when it names one, itself or by an alias.
    pub fn canonical(&self, name: &str) -> Option<&'static str> {
        match self.0.get(name) {
            Some(command) => Some(command),
            None => (usages())
                .find(|(known, _)| *known == name)
                .map(|(name, _)| name),
        }
    }
    /// Each alias, the command it runs, and that command's argument.
    pub fn rows(&self) -> impl Iterator<Item = (&str, &'static str, Option<&'static str>)> {
        (self.0.iter()).map(|(alias, command)| {
            let argument = (usages())
                .find(|(name, _)| name == command)
                .and_then(|(_, argument)| argument);
            (alias.as_str(), *command, argument)
        })
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Each name a line may be typed with, and whether it takes an argument: the
/// commands, then the aliases of the ones that do.
pub fn names(aliases: &Aliases) -> Vec<(String, bool)> {
    let mut names: Vec<(String, bool)> = (usages())
        .map(|(name, argument)| (name.to_owned(), argument.is_some()))
        .collect();
    for (alias, _, argument) in aliases.rows() {
        names.push((alias.to_owned(), argument.is_some()));
    }
    names
}

/// Each command's name and argument, from HELP.
pub fn usages() -> impl Iterator<Item = (&'static str, Option<&'static str>)> {
    HELP.lines().filter_map(|line| {
        let mut words = line.strip_prefix('/')?.split_whitespace();
        let argument = |word: &&str| {
            word.trim_matches(['[', ']'])
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b == b'|')
        };
        Some((words.next()?, words.next().filter(argument)))
    })
}

/// Each command's name, usage, and what it does, from HELP.
pub fn entries() -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    HELP.lines().filter_map(|line| {
        let (usage, what) = line.strip_prefix('/')?.split_once("  ")?;
        let name = usage.split_whitespace().next()?;
        Some((name, usage, what.trim()))
    })
}

/// Each key, or group of them, and what it does, from HELP.
pub fn keys() -> impl Iterator<Item = (&'static str, &'static str)> {
    HELP.lines()
        .filter_map(row)
        .filter(|(name, _)| !name.starts_with('/'))
}

/// One help row: the name or usage, then what it does. A heading row, which
/// names a part of HELP, has no second column.
fn row(line: &'static str) -> Option<(&'static str, &'static str)> {
    let (name, what) = line.split_once("  ")?;
    (!name.is_empty() && !what.trim().is_empty()).then(|| (name, what.trim()))
}

/// The headings of HELP's two parts.
pub fn headings() -> impl Iterator<Item = &'static str> {
    HELP.lines()
        .filter(|line| !line.is_empty() && !line.contains("  "))
}

/// A `/` line that fits its usage, by the name it was typed with or by the
/// command that name stands for.
#[derive(Debug, PartialEq, Eq)]
pub struct Command {
    pub name: &'static str,
    pub arg: Option<String>,
}
pub fn parse(text: &str, aliases: &Aliases) -> Result<Command> {
    let mut words = text.split_whitespace();
    let typed = words.next().unwrap_or("");
    let name = aliases
        .canonical(typed)
        .ok_or(Error::new("UnknownCommand"))?;
    let usage = (usages())
        .find(|(known, _)| *known == name)
        .and_then(|(_, argument)| argument);
    // `TEXT` takes the rest of the line, spaces and all.
    if usage == Some("[TEXT]") {
        let rest = text.trim_start()[typed.len()..].trim();
        let arg = (!rest.is_empty()).then(|| rest.to_owned());
        return Ok(Command { name, arg });
    }
    let arg = words.next();
    let fits = match (usage, arg) {
        (_, None) => true,
        (None, Some(_)) => false,
        (Some(usage), Some(arg)) => usage != "[N]" || arg.parse::<usize>().is_ok(),
    };
    if !fits || words.next().is_some() {
        return Err(Error::new("InvalidArgument"));
    }
    let arg = arg.map(str::to_owned);
    Ok(Command { name, arg })
}

/// A command that costs something, asked about before it runs.
#[derive(Debug, PartialEq, Eq)]
pub struct Confirm {
    pub question: String,
    pub command: Command,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_fit_their_usage() {
        let parse_default = |text: &str| parse(text, &Aliases::default());
        for (text, name, arg) in [
            (" new ", "new", None),
            ("new plan", "new", Some("plan")),
            (
                "new MiMo V2.6 Pro [EXPENSIVE]",
                "new",
                Some("MiMo V2.6 Pro [EXPENSIVE]"),
            ),
            ("profile x", "profile", Some("x")),
            (
                "profile MiMo V2.6 Pro [EXPENSIVE]",
                "profile",
                Some("MiMo V2.6 Pro [EXPENSIVE]"),
            ),
            ("profile  GLM 5.3 Flash ", "profile", Some("GLM 5.3 Flash")),
            ("rewind 2", "rewind", Some("2")),
            ("archive", "archive", None),
            (" archive ", "archive", None),
            ("delete", "delete", None),
            ("session k7m2x9qd", "session", Some("k7m2x9qd")),
            ("session my plan", "session", Some("my plan")),
            ("compact ", "compact", None),
            ("shell", "shell", None),
            (
                "shell env\n-C\n/srv\nbash\n-c\n",
                "shell",
                Some("env\n-C\n/srv\nbash\n-c"),
            ),
            ("cache", "cache", None),
            (
                "compact  keep the plan\n and the tests\n",
                "compact",
                Some("keep the plan\n and the tests"),
            ),
        ] {
            let arg = arg.map(str::to_owned);
            assert_eq!(parse_default(text), Ok(Command { name, arg }), "{text:?}");
        }
        assert!(parse_default("cache on").is_err());
        let bad = ["rewind x y", "help y", "rewind x", "archive now", "q q"];
        for bad in bad {
            let error = parse_default(bad).unwrap_err();
            assert_eq!(error.name(), "InvalidArgument", "{bad}");
        }
        for unknown in ["nope", "resume", "tool", "thinking", ""] {
            assert_eq!(parse_default(unknown).unwrap_err().name(), "UnknownCommand");
        }
    }

    #[test]
    fn an_alias_runs_the_command_it_names_and_says_whose_name_it_is() {
        let aliases = Aliases::new(&BTreeMap::from([
            ("s".to_owned(), "session".to_owned()),
            ("hide".to_owned(), "archive".to_owned()),
        ]))
        .unwrap();
        // A command keeps its own name, and a word it does not know stays
        // unknown.
        for (text, name, arg) in [
            ("s plan", "session", Some("plan")),
            ("hide", "archive", None),
            ("session a", "session", Some("a")),
        ] {
            let arg = arg.map(str::to_owned);
            assert_eq!(parse(text, &aliases), Ok(Command { name, arg }), "{text}");
        }
        let unknown = parse("undo", &aliases).unwrap_err();
        assert_eq!(unknown.name(), "UnknownCommand");
        // Completing offers both names, and says which take an argument.
        let names = names(&aliases);
        for (name, takes) in [("session", true), ("s", true), ("hide", false)] {
            assert!(names.contains(&(name.to_owned(), takes)), "{name}");
        }
    }

    #[test]
    fn a_name_a_command_holds_is_no_alias_and_a_command_it_cannot_name_is_none() {
        let alias = |name: &str, command: &str| {
            Aliases::new(&BTreeMap::from([(name.to_owned(), command.to_owned())]))
        };
        assert!(alias("s", "session").is_ok());
        for (name, command) in [
            ("session", "new"),
            ("new", "new"),
            ("s", "nope"),
            ("", "new"),
            ("a b", "new"),
            ("-", "new"),
            (&"a".repeat(33), "new"),
        ] {
            let failed = alias(name, command).unwrap_err();
            assert_eq!(failed.name(), "InvalidAlias", "{name} {command}");
            assert!(failed.report(false).contains(name), "{failed}");
        }
    }

    #[test]
    fn every_command_has_a_usage_and_a_description() {
        let entries: Vec<_> = entries().collect();
        assert_eq!(entries.len(), usages().count());
        assert!(entries.contains(&("profile", "profile [TEXT]", "switch profile, or pick one")));
        assert!(entries.contains(&(
            "archive",
            "archive",
            "hide this session, and its child sessions, then start a new one; their files stay"
        )));
        assert!(entries.contains(&(
            "delete",
            "delete",
            "delete this session, and its child sessions, then start a new one; their files are gone"
        )));
        assert!(entries.contains(&("q", "q", "quit")));
        assert!(entries.iter().any(|(name, usage, what)| {
            *name == "shell" && *usage == "shell [TEXT]" && what.contains("one word per line")
        }));
    }
}
