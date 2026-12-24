//! Generated command help and manual formatting.
use super::*;

/// The facts help adds before the commands: what a reader needs first, and
/// where the rest is.
pub(super) const NOTES: &[&str] = &[
    "Bare lh and attach open a terminal client of the daemon. --session names an id or a unique beginning with the same number of / parts, including a child id; otherwise a session is created. run submits one prompt and follows the turn that takes it; --session new creates an unattended session. --prompt-file - reads stdin. --continue sends no prompt: a turn that failed, was stopped or was cut by a restart goes on as if it had not.",
    "--profile, --model, --name, --effort and --shell say what the session is to be before the prompt goes (and fork takes them for the copy): a new one is made so, and one that --session names is changed, as from within. --model NAME runs the session on a model of the configuration instead of the one its profile names, written as models/NAME or by its key there: the provider, the window, the efforts and the rates are that model's, and a name the file has no model of is refused with the ones it does. An effort is default, none, minimal, low, medium, high, xhigh or max: those its model offers. A session that refuses is left as it was, and nothing is sent to it: one at work refuses another profile, and takes a name or an effort when its turn ends. --auto is for a new session only.",
    "run prints the final reply, or with --json one event a line as the run goes: session, started, reasoning_delta, text_delta, discarded, request, reply, call_ended, refreshed, approval, and end, which is always the last and holds the reply. Events and fields may be added; none is renamed or removed within the version the session event says. A new id is printed on stderr in text mode, or in the session event in JSON mode. An attended tree's question stays open and run exits 4. A session run makes is put away unless --listed says it is listed. A connection that is lost is made again under the same client: run catches up on what the log has, follows the turn to its end, and says interrupted when the owner cut that turn short. --timeout SECONDS ends a turn that lasts longer, as a signal ends it, and says so.",
    "next opens the first session that asks, failed, or finished unseen. With none it prints no session needs you. It never creates a session.",
    "sessions prints the list once, or each later change with --watch. --json prints one Brief per line, and for a session that left the list its id with gone: true and, for a delete, deleted: true. Every session is listed, a put-away one marked archived; --archived keeps only those, and --watch follows them too. sessions seen says the turn each chosen session ended was looked at, so that it stops asking for the person: it takes --unseen, --failed, --headless or --all, or the ids named, and says how many it marked and which. --headless is a root that no attended client began or prompted, as lh run begins one; one attended prompt makes it attended for good, and it is headless no more.",
    "archive puts a session away: its root is marked archived in the state directory, and every session beneath it is put away with it. Nothing moves, so a session put away keeps running and can be prompted; restore clears the mark. sessions --archived lists what is put away. With --unseen, --failed, --idle, --headless or --all it puts away every root of the list that stands so and that nothing runs in, and says how many and which; one id written alone says nothing. A session at work is put away only when it is named. Putting away a session that is already put away, or restoring one that is listed, changes nothing and succeeds. SESSION is named as for --session.",
    "delete removes a session and its agents from sessions: its files are gone, and no command brings it back. A session in which anything runs stays: stop it first. With --unseen, --failed, --idle, --headless or --all it deletes every root that stands so and that nothing runs in, which is why that form needs --yes, and says how many and which; one id written alone says nothing. A filter reaches the sessions put away as well. SESSION is named as for --session.",
    "fork copies a session, with its agents, as a new session that shares nothing with it, and prints the new id: go on in it another way, or with --profile, --model, --name, --effort or --shell, and the first stays as it was. A session at work is copied as it is at that moment: in the copy its turn ended there. A copy is put away unless --listed says it is listed. A session put away is copied like any other.",
    "warm sends the prefix the next turn would send, as that turn sends it, to the provider, and asks for the least answer it takes, so that the model finds the prefix in its prompt cache: the conversation is left as it was, and the exchange alone is written down, with what the provider metered. This is the only warm there is: nothing warms a session on its own, and no setting makes one. A session at work, or one whose conversation has not begun, is refused and nothing is sent. SESSION is named as for --session.",
    "--state-dir selects the daemon and its sessions. --config selects the configuration of a newly started daemon and fails with ConfigMismatch if an already running daemon uses a different configuration (restart it or use another --state-dir); the terminal reads its theme from it each time it starts. With no configuration yet, lh in a terminal asks what to run on and writes one, and lh config default prints one to start from; lh paths prints where the configuration, state, socket, log and login are.",
    "--host names a daemon elsewhere by the command that reaches it: /bin/sh runs COMMAND, whose stdin and stdout are the connection, and nothing is started or stored here. lh pipe is the other end: --host 'ssh box lh pipe' is a client here of the sessions on box, started there if there is no daemon, with the configuration there. Who may reach a daemon is whoever may run the command: lh adds no accounts. Both ends are the same lh. A new session's shells start in the client's directory, by its name there, unless --shell says where one runs.",
    "serve carries the daemon's lines over plain HTTP and prints the address it listens at: web builds also serve the bundled browser client at that address. --listen is HOST:PORT on this machine only, 127.0.0.1:10804 unless said, where a key in the address keeps other users and other pages out (it is the file serve.key of the state directory: keep the address private; remove the file for another key); or the path of a socket file, private to you, for a proxy or a tunnel to stand in front of. A socket file a service manager passes (systemd's LISTEN_FDS, one, as descriptor 3) is taken instead of --listen, as it is: the manager decides who may reach it and when serve starts. Reaching it from another machine, the certificate and who is let in are that program's: lh adds no accounts. --public-url is the address a phone reaches this serve at, and what the pairing code it draws is made for: a scheme, a host, and the path a proxy mounts it under. With it a browser or an app pairs once by scanning that code, and keeps a grant of its own, which serve.creds in the state directory holds and a person forgets by removing its line; without it, only this machine opens the page, as the printed address says.",
    "A client starts the daemon when there is none. A daemon that is another lh than the client, after an update, leaves when no turn runs and it has no other client, and the client starts its own; --build says which lh a daemon is. A daemon with no client and no turn running leaves after --rest seconds, five minutes unless said and never with 0: whoever comes next starts one.",
    "Views share execution, queued prompts and approvals. Closing a client leaves accepted work running. A run signal withdraws its queued prompt or stops the turn that took it.",
    "Exit codes: 0 completed/allowed, 1 failure, 2 usage, 3 policy denied, 4 approval required, 5 auth needs login, 130 cancelled or signal.",
    "--auto allows calls that policy would ask about in a new session tree while keeping deny rules enforced. policy check still reports the configured policy. Rules are not a sandbox.",
    "Environment: drafts and configuration are edited with $VISUAL, else $EDITOR, else vi. NO_COLOR, set and not empty, turns colors off; COLORTERM of truecolor or 24bit shows hex colors as written. TERM=dumb refuses the terminal client. LH_DEBUG adds to an error where in lh it was made. Files are found under XDG_CONFIG_HOME and XDG_STATE_HOME, else under HOME.",
    "A new session's shells are the records its profile lists, each a tool of its name: what a command runs through, where it runs, and what it runs on. --shell [NAME=]VALUE says where one runs instead: VALUE is the target of the shell NAME, or of the profile's first shell when it names none, a directory here or a host or container there. Older logs are not converted.",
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
    writeln!(out, "  Session format: {}.", lh_client::record::VERSION)?;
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
/// Print usage for each matching command spec (one command or a command family).
pub(super) fn specs_help(specs: &[&Spec], out: &mut dyn Write) -> Result<()> {
    for spec in specs {
        command_help(spec, out)?;
    }
    Ok(())
}

/// Exact command or command family named by `lh help ...` (no trailing flags or bogus words).
pub(super) fn help_exact(args: &[String]) -> Vec<&'static Spec> {
    if args
        .iter()
        .any(|arg| arg.is_empty() || arg.starts_with('-'))
        || args.is_empty()
    {
        return Vec::new();
    }

    let words = args.join(" ");
    if let Some(found) = SPECS
        .iter()
        .find(|spec| !spec.0.is_empty() && spec.0 == words)
    {
        return vec![found];
    }

    family(&words)
}

/// The command(s) `args` names before a trailing `--help` / `-h`: one exact
/// command, a command family (`config`, `mcp`, `auth`, `policy`), or the
/// leading command words before options/arguments.
pub(super) fn help_flag(args: &[String]) -> Vec<&'static Spec> {
    if args.is_empty() {
        return Vec::new();
    }

    let lead: Vec<&str> = args
        .iter()
        .take_while(|arg| !arg.starts_with("--"))
        .map(String::as_str)
        .collect();
    if !lead.is_empty() {
        let words = lead.join(" ");
        if let Some(found) = SPECS
            .iter()
            .find(|spec| !spec.0.is_empty() && spec.0 == words)
        {
            return vec![found];
        }
        let group = family(&words);
        if !group.is_empty() {
            return group;
        }
    }

    spec(args).into_iter().collect()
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
    writeln!(out, "Session format: {}.", lh_client::record::VERSION)?;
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
