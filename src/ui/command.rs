//! The `:` commands: their help, which is also their grammar, and parsing.
use crate::error::{Error, Result};

/// The keys, then the `:` commands. Each command line is its grammar: the
/// name, then its argument, bracketed when optional: `N` a number, `TEXT`
/// and `DIR` the rest of the line.
pub const HELP: &str = "\
enter sends, or queues while a turn runs · shift-enter adds a line · esc edits the conversation in $EDITOR · ctrl-c cancels, clears, or exits
ctrl-w ctrl-u delete a word, to the line start · ctrl-a ctrl-e jump to the line's start or end
ctrl-z ctrl-shift-z take back a change, or put it back
left, right, home, end, backspace and delete move and edit
up and down move between lines, then step through sent prompts at the edges · tab completes
:new [TEXT]         start a new session, named TEXT
:name [TEXT]        name this session, or clear the name
:profile [TEXT]     switch profile, or list
:effort [VALUE]     set reasoning effort, or list
:cd DIR             change the working directory, as a path (/, ~/, or ./)
:resume [N]         open session N, or list
:rewind [N]         drop the last N prompts (default 1) and edit the first
:compact [TEXT]     summarize and drop the work so far, with TEXT or the compaction prompt
:tool [N]           open tool call N's record (default the last) in $PAGER
:thinking           show or hide thinking
:help               show this
:q                  quit";

/// Each command's name and argument, from HELP.
pub fn usages() -> impl Iterator<Item = (&'static str, Option<&'static str>)> {
    HELP.lines().filter_map(|line| {
        let mut words = line.strip_prefix(':')?.split_whitespace();
        let argument = |word: &&str| {
            word.trim_matches(['[', ']'])
                .bytes()
                .all(|b| b.is_ascii_uppercase())
        };
        Some((words.next()?, words.next().filter(argument)))
    })
}

/// A `:` line that fits its usage.
#[derive(Debug, PartialEq, Eq)]
pub struct Command {
    pub name: &'static str,
    pub arg: Option<String>,
}
impl Command {
    pub fn number(&self) -> Option<usize> {
        self.arg.as_ref()?.parse().ok()
    }
}
pub fn parse(text: &str) -> Result<Command> {
    let mut words = text.split_whitespace();
    let name = words.next().unwrap_or("");
    let (name, usage) = (usages().find(|(n, _)| *n == name)).ok_or(Error::new("UnknownCommand"))?;
    // `TEXT` and `DIR` take the rest of the line, so a path may hold spaces.
    if matches!(usage, Some("[TEXT]") | Some("DIR")) {
        let rest = text.trim_start()[name.len()..].trim();
        let arg = (!rest.is_empty()).then(|| rest.to_owned());
        if usage == Some("DIR") && arg.is_none() {
            return Err(Error::new("InvalidArgument"));
        }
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
        assert_eq!(parse("resume 2").unwrap().number(), Some(2));
        assert_eq!(parse("cd ./sub"), command("cd", Some("./sub")));
        assert_eq!(parse("cd  ~/my dir "), command("cd", Some("~/my dir")));
        assert_eq!(
            parse("cd /a/../b").unwrap().arg.as_deref(),
            Some("/a/../b"),
            "the path is kept as written; the handler folds it"
        );
        assert_eq!(parse("cd").unwrap_err().name(), "InvalidArgument");
        assert_eq!(parse("tool"), command("tool", None));
        assert_eq!(parse("thinking"), command("thinking", None));
        assert_eq!(parse("compact "), command("compact", None));
        let text = Some("keep the plan\n and the tests");
        assert_eq!(
            parse("compact  keep the plan\n and the tests\n"),
            command("compact", text)
        );
        for bad in ["resume x", "tool y", "rewind x", "q q"] {
            assert_eq!(parse(bad).unwrap_err().name(), "InvalidArgument", "{bad}");
        }
        for unknown in ["nope", "set", ""] {
            assert_eq!(parse(unknown).unwrap_err().name(), "UnknownCommand");
        }
    }
}
