//! Generated command help and manual formatting.
use super::*;

/// The facts help adds before the commands: what a reader needs first, and
/// where the rest is.
pub(super) const NOTES: &[&str] = &[
    "Bare lh opens the terminal UI in a new session; --session resumes one, by \
     id, unique recorded name, or a path that starts with /, ./, ../ or ~/.",
    "run sends one message through the shared authority and stops at the \
     first approval; a busy session is refused. --session new selects a new id \
     under the state root and prints it on stderr. Tty stderr shows progress. \
     --prompt-file - reads stdin.",
    "status, send and cancel control existing local sessions only. Pass the \
     opaque busy target from status unchanged to send or cancel; stale targets \
     refuse, never start work. A receipt means durable prompt admission, not \
     task completion. Never retry an uncertain send automatically.",
    "status/cancel --no-config skips config only against an already-live \
     compatible authority. It creates no runtime, session or file. Unflagged \
     controls require config; send always requires config.",
    "Efforts: default, none, minimal, low, medium, high, xhigh, max; only the \
     selected profile's offered values are accepted.",
    "Exit codes: 0 completed/allowed, 1 failure or uncertain outcome, 2 usage, \
     3 policy denied, 4 approval required, 5 auth needs login, 6 stale target \
     (RuntimeChanged/RuntimeIncarnation), 130 cancelled or signal.",
    "Views of one session share its execution, queued input, approvals and \
     cancellation, through one private local runtime. Closing a view does \
     not cancel accepted work. A cancel stops the turn's own work; children \
     it started run on and the turn ends with them, unless another cancel \
     stops them too.",
    "In run or a UI, SIGINT and SIGTERM request cancellation; HUP or lost \
     output detach without one, and the work goes on. An uncertain shared \
     status is not a task-done claim, and is never retried.",
    "serve --bind/--port takes only 127.0.0.1 or ::1, and prints a private \
     startup link to open in desktop Chrome or Brave. --socket PATH --origin \
     URL is for the phone, behind authenticated TLS.",
    "--auto on lh, run or serve allows every call without consulting the \
     policy, including its programs, and records no rule; the terminal shows \
     it in the status line. policy check still reports the configured policy.",
    "Policy rules are regexes over a call's whole text: the last match wins, \
     and a call none matches asks. Rules are not a sandbox.",
    "A new session runs its profile's shell command once, here, and keeps the \
     shell it prints, not a working directory; /shell changes it. Older logs \
     are not converted.",
];
/// The row above the commands and the row naming the rest of the reference,
/// each wrapped with its prose.
pub(super) const TITLE: &str =
    "lh — lever harness: streaming inference, rule-checked commands, private logs";
pub(super) const DETAILS: &str = "lh config help covers every config field.";
/// The flags that are not commands, and what each does, as help and the page
/// list them.
pub(super) const FLAGS: &[(&str, &str)] = &[
    (
        "lh --help | lh -h | lh help",
        "print this text; CMD --help or help CMD shows command usage",
    ),
    ("lh --version", "print the program's name and version"),
    ("lh --man", "print this manual as a man page"),
];
/// The column help wraps at, and what sets its rows apart: a usage continues
/// under its words, its description under those, a note under its text.
pub(super) const HELP_WIDTH: usize = 78;
pub(super) const DESCRIPTION_INDENT: &str = "    ";
pub(super) const NOTE_INDENT: &str = "  ";

/// The words a row opens with, plus a space before its usage, so a command
/// with no options ends its words.
pub(super) fn row_lead(words: &str, usage: &str) -> String {
    let space = if words.is_empty() || usage.is_empty() {
        ""
    } else {
        " "
    };
    format!("  lh {words}{space}")
}

/// What `--help` prints: every command with its usage line, which is also its
/// grammar, a one-line description, and the notes a reader needs first.
pub(super) fn help(out: &mut dyn Write) -> Result<()> {
    for row in wrap(TITLE, HELP_WIDTH) {
        writeln!(out, "{row}")?;
    }
    writeln!(out, "\ncommands:")?;
    for spec in SPECS {
        command_help(spec, out)?;
    }
    for (usage, what) in FLAGS {
        writeln!(out, "  {usage}")?;
        writeln!(out, "{DESCRIPTION_INDENT}{what}")?;
    }
    writeln!(out, "\nnotes:")?;
    let room = HELP_WIDTH
        .saturating_sub(NOTE_INDENT.len() + 2)
        .max(COMPACT);
    for note in NOTES {
        for (index, row) in wrap(note, room).into_iter().enumerate() {
            let lead = if index > 0 { NOTE_INDENT } else { "- " };
            writeln!(out, "{lead}{row}")?;
        }
    }
    writeln!(out, "  Session format: {}.", session::VERSION)?;
    writeln!(out)?;
    for row in wrap(DETAILS, HELP_WIDTH) {
        writeln!(out, "{row}")?;
    }
    out.flush()?;
    Ok(())
}
/// A command's real grammar, without parsing its required invocation values.
pub(super) fn command_help((words, usage, what, _): &Spec, out: &mut dyn Write) -> Result<()> {
    // The usage line is the grammar and stays whole: it breaks at its
    // spaces, and what follows lines up under it.
    let lead = row_lead(words, usage);
    let hang = " ".repeat(lead.len());
    let room = HELP_WIDTH.saturating_sub(lead.len()).max(COMPACT);
    for (index, row) in wrap(usage, room).into_iter().enumerate() {
        let lead = if index == 0 { &lead } else { &hang };
        writeln!(out, "{lead}{row}")?;
    }
    let room = HELP_WIDTH
        .saturating_sub(DESCRIPTION_INDENT.len())
        .max(COMPACT);
    for row in wrap(what, room) {
        writeln!(out, "{DESCRIPTION_INDENT}{row}")?;
    }
    out.flush()?;
    Ok(())
}
pub(super) fn help_spec(args: &[String]) -> Option<&'static Spec> {
    let words = args.join(" ");
    SPECS.iter().find(|spec| spec.0 == words)
}
/// What `--man` prints: the page `man lh` shows, with the commands, their
/// notes, and the config manual below. Its prose is never wrapped here: the
/// page's width is the reader's.
pub(super) fn man_page(out: &mut dyn Write) -> Result<()> {
    writeln!(out, ".TH LH 1")?;
    writeln!(out, ".SH NAME")?;
    writeln!(out, "{}", TITLE.replacen(" — ", " \\- ", 1))?;
    writeln!(out, ".SH SYNOPSIS")?;
    writeln!(out, ".B lh")?;
    writeln!(out, ".RI [ command ]")?;
    writeln!(out, ".RI [ options ]")?;
    writeln!(out, ".SH COMMANDS")?;
    for (words, usage, what, _) in SPECS {
        let words = match words.is_empty() {
            true => "lh".to_owned(),
            false => format!("lh {words}"),
        };
        entry(out, &words, usage, what)?;
    }
    for (usage, what) in FLAGS {
        entry(out, usage, "", what)?;
    }
    writeln!(out, ".SH NOTES")?;
    for note in NOTES {
        writeln!(out, ".IP \\[bu] 2")?;
        writeln!(out, "{}", roff::inline(note))?;
    }
    writeln!(out, "Session format: {}.", session::VERSION)?;
    // Default bindings use the same action data as configured UI help;
    // producing a manual never loads the user's configuration.
    writeln!(out, ".SH KEYS AND COMMANDS")?;
    writeln!(out, ".SS keys")?;
    for (key, what) in lh_core::keys::Bindings::default().help(|_| true) {
        writeln!(
            out,
            ".IP \"{}\" 2\n{}",
            roff::text(&key.name()),
            roff::text(&what)
        )?;
    }
    writeln!(out, ".SS commands")?;
    for (_, usage, what) in lh_core::command::entries() {
        writeln!(
            out,
            ".IP \"/{}\" 2\n{}",
            roff::text(usage),
            roff::text(what)
        )?;
    }
    out.write_all(lh_config::manual::man().as_bytes())?;
    out.flush()?;
    Ok(())
}
/// One command or flag as a page entry: its words on the tag line, its usage,
/// then what it does.
pub(super) fn entry(out: &mut dyn Write, words: &str, usage: &str, what: &str) -> Result<()> {
    writeln!(out, ".TP")?;
    writeln!(out, ".B \"{}\"", roff::text(words))?;
    if !usage.is_empty() {
        writeln!(out, "{}", roff::text(usage))?;
        writeln!(out, ".br")?;
    }
    writeln!(out, "{}", roff::inline(what))?;
    Ok(())
}

/// The narrowest a help row of prose gets, however narrow the screen: the text
/// wraps for the reader, never for the writer.
pub(super) const COMPACT: usize = 20;

/// `text` broken at its spaces into rows of at most `width` columns. A word
/// wider than a row keeps a row of its own; every help word is one cell.
pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut rows = vec![String::new()];
    let mut used = 0;
    for unit in units(text) {
        // A unit wider than the row, such as a long option and its value, breaks
        // anyway: the row has to fit.
        let pieces: Vec<String> = match unit.len() > width {
            true => (unit.split(' ')).map(str::to_owned).collect(),
            false => vec![unit],
        };
        for word in &pieces {
            let row = rows.last_mut().unwrap();
            if used > 0 && used + 1 + word.len() > width {
                rows.push(word.clone());
                used = word.len();
            } else {
                if used > 0 {
                    row.push(' ');
                    used += 1;
                }
                row.push_str(word);
                used += word.len();
            }
        }
    }
    rows
}

/// The units of `text`: its words, except that a `[…]` or `(…)` group is one
/// unit however long, so a usage line never breaks between an option and its
/// value.
pub(super) fn units(text: &str) -> Vec<String> {
    let mut units = Vec::new();
    let mut unit = String::new();
    let mut close = None;
    for word in text.split(' ') {
        if !unit.is_empty() {
            unit.push(' ');
        }
        unit.push_str(word);
        match close {
            // Inside a group, which ends with the word that closes it.
            Some(end) => {
                if word.contains(end) {
                    close = None;
                    units.push(std::mem::take(&mut unit));
                }
            }
            None => {
                let end = match word.chars().find(|ch| *ch == '[' || *ch == '(') {
                    Some('[') => Some(']'),
                    Some(_) => Some(')'),
                    None => None,
                };
                match end {
                    None => units.push(std::mem::take(&mut unit)),
                    // A group that opens and closes in one word is whole.
                    Some(end) if word.contains(end) => units.push(std::mem::take(&mut unit)),
                    Some(end) => close = Some(end),
                }
            }
        }
    }
    if !unit.is_empty() {
        units.push(unit);
    }
    units
}
