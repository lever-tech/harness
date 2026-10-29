//! The `/` commands: their help, which is also their grammar, and parsing.
use crate::error::{Error, Result};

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
esc  close a list, else return to the newest row; twice: cancel a turn, then clear the prompt
ctrl-g  edit the whole conversation in $VISUAL or $EDITOR
ctrl-c  cancel the turn; else clear the prompt, which up brings back; else exit
ctrl-d  exit
up, down  move between lines, then through sent prompts
pgup, pgdn, shift-up, shift-down, wheel  read the transcript further back or nearer the newest row
left, right, home, end, backspace, delete  move and edit
ctrl-w, ctrl-u  delete a word, or to the line's start
ctrl-a, ctrl-e  jump to the line's start or end
typing /  list the commands, filtered as you type
tab  complete a / command or $ snippet, or list them
ctrl-p  open every command over the prompt, filling it and never sending it
in a list  typing filters, up and down move, enter picks, tab fills in, esc closes
commands
/new [TEXT]  start a new session, named TEXT
/name [TEXT]  name this session, or clear the name
/profile [TEXT]  switch profile, or pick one
/effort [VALUE]  set reasoning effort, or pick one
/environment  edit the launcher in effect for this session, one word per line; /profile replaces it
/session [TEXT]  open a session by id, name, or profile, or pick one
/rewind [N]  drop the last N prompts and edit the first, or pick how many
/remove  delete this session, its files and its child sessions, then start a new one
/compact [TEXT]  summarize without tools, drop older messages, and stop unless more work is queued; TEXT replaces the compaction prompt
/help  show the keys and the commands
/q  quit";

/// Each key, or group of them, and what it does, from HELP.
pub fn keys() -> impl Iterator<Item = (&'static str, &'static str)> {
    HELP.lines()
        .filter_map(row)
        .filter(|(name, _)| !name.starts_with('/'))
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

/// A `/` line that fits its usage.
#[derive(Debug, PartialEq, Eq)]
pub struct Command {
    pub name: &'static str,
    pub arg: Option<String>,
}
pub fn parse(text: &str) -> Result<Command> {
    let mut words = text.split_whitespace();
    let name = words.next().unwrap_or("");
    let (name, usage) = (usages().find(|(n, _)| *n == name)).ok_or(Error::new("UnknownCommand"))?;
    // `TEXT` takes the rest of the line, spaces and all.
    if usage == Some("[TEXT]") {
        let rest = text.trim_start()[name.len()..].trim();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_fit_their_usage() {
        let command = |name, arg: Option<&str>| {
            let arg = arg.map(str::to_owned);
            Ok(Command { name, arg })
        };
        assert_eq!(parse(" new "), command("new", None));
        assert_eq!(parse("new plan"), command("new", Some("plan")));
        assert_eq!(
            parse("new MiMo V2.6 Pro [EXPENSIVE]"),
            command("new", Some("MiMo V2.6 Pro [EXPENSIVE]"))
        );
        assert_eq!(parse("profile x"), command("profile", Some("x")));
        assert_eq!(
            parse("profile MiMo V2.6 Pro [EXPENSIVE]"),
            command("profile", Some("MiMo V2.6 Pro [EXPENSIVE]"))
        );
        assert_eq!(
            parse("profile  GLM 5.3 Flash "),
            command("profile", Some("GLM 5.3 Flash"))
        );
        assert_eq!(parse("rewind 2"), command("rewind", Some("2")));
        assert_eq!(parse("remove"), command("remove", None));
        assert_eq!(parse(" remove "), command("remove", None));
        assert_eq!(
            parse("session k7m2x9qd"),
            command("session", Some("k7m2x9qd"))
        );
        assert_eq!(
            parse("session my plan"),
            command("session", Some("my plan"))
        );
        assert_eq!(parse("compact "), command("compact", None));
        assert_eq!(parse("environment"), command("environment", None));
        assert_eq!(
            parse("environment bash").unwrap_err().name(),
            "InvalidArgument"
        );
        let text = Some("keep the plan\n and the tests");
        assert_eq!(
            parse("compact  keep the plan\n and the tests\n"),
            command("compact", text)
        );
        for bad in ["rewind x y", "help y", "rewind x", "remove now", "q q"] {
            assert_eq!(parse(bad).unwrap_err().name(), "InvalidArgument", "{bad}");
        }
        for unknown in ["nope", "resume", "tool", "thinking", ""] {
            assert_eq!(parse(unknown).unwrap_err().name(), "UnknownCommand");
        }
    }

    #[test]
    fn every_help_line_is_a_heading_or_a_name_with_what_it_does() {
        assert_eq!(headings().collect::<Vec<_>>(), ["keys", "commands"]);
        let named: Vec<_> = keys().collect();
        assert!(named.contains(&(
            "ctrl-g",
            "edit the whole conversation in $VISUAL or $EDITOR"
        )));
        assert!(
            named
                .iter()
                .all(|(name, what)| !name.starts_with('/') && !what.trim().is_empty()),
            "{named:?}"
        );
        // Every line with a second column is one row or the other: the two
        // halves of the help read the same way.
        let rows = HELP.lines().filter(|line| line.contains("  ")).count();
        assert_eq!(named.len() + entries().count(), rows);
        assert_eq!(usages().count(), entries().count());
    }

    #[test]
    fn every_command_has_a_usage_and_a_description() {
        let entries: Vec<_> = entries().collect();
        assert_eq!(entries.len(), usages().count());
        assert!(entries.contains(&("profile", "profile [TEXT]", "switch profile, or pick one")));
        assert!(entries.contains(&(
            "remove",
            "remove",
            "delete this session, its files and its child sessions, then start a new one"
        )));
        assert!(entries.contains(&("q", "q", "quit")));
        assert!(entries.iter().any(|(name, usage, what)| {
            *name == "environment" && *usage == "environment" && what.contains("launcher")
        }));
    }
}
