//! The `/` commands: their help, which is also their grammar, parsing, and
//! the question a costly one is asked before it runs.
use crate::error::{Error, Result};

/// The keys, then the `/` commands. Each command line is its grammar: the
/// name, then its argument, bracketed when optional: `N` a number, `TEXT`
/// the rest of the line, `A|B` a word of either kind.
pub const HELP: &str = "\
default keys: enter sends, or queues while a turn runs; with empty input, interrupts and sends queued messages · shift-enter adds a line · esc closes a list, else returns to the newest row, else twice cancels a turn or clears the prompt · ctrl-g edits the conversation in $EDITOR · ctrl-c cancels, clears (up brings it back), or exits · ctrl-d exits
pgup and pgdn read the transcript further back and nearer the newest row, as shift-up and shift-down and the wheel do
ctrl-w ctrl-u delete a word, to the line start · ctrl-a ctrl-e jump to the line's start or end
left, right, home, end, backspace and delete move and edit
up and down move between lines, then step through sent prompts at the edges
typing / lists the commands, filtered as you type · tab completes a / command or $ snippet, or lists them · in a list, typing filters, up and down move, enter picks, tab fills in, esc closes
ctrl+p opens every command over what is typed, filling the prompt with the choice and never sending it
/new [TEXT]         start a new session, named TEXT
/name [TEXT]        name this session, or clear the name
/profile [TEXT]     switch profile, or pick one
/effort [VALUE]     set reasoning effort, or pick one
/environment        edit the launcher in effect for this session, one word per line; /profile replaces it
/session [TEXT]     open a session by id, name, or profile, or pick one
/rewind [N]         drop the last N prompts and edit the first, or pick how many
/remove             delete this session, its files and its child sessions, then start a new one
/compact [TEXT]     summarize without tools, drop older messages, and stop unless more work is queued; TEXT replaces the compaction prompt
/help               show this
/q                  quit";

/// Each command's name and argument, from HELP.
/// Every `/` command as a pick item: the name a `value` holds, the usage a
/// label shows, and the one line that says what it does.
pub fn items() -> Vec<crate::pick::Item> {
    entries()
        .map(|(name, usage, what)| crate::pick::Item {
            value: name.into(),
            label: usage.into(),
            detail: what.into(),
            ..crate::pick::Item::default()
        })
        .collect()
}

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
