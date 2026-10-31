//! Small explicit grammar; help and validation share the same command table.
mod control;
use crate::{
    record::Failure,
    turn::{self, Event, Task},
    ui,
};
use lh_config::roff;
use lh_core::error::{Error, Fact, Result};
use lh_core::{conversation::Role, error::Class, text};
use lh_core::{
    policy::Action, policy::Rules, policy::Verdict, record::Attempt, record::Outcome,
    record::PolicyRecord, record::Record, wire::Effort,
};
use lh_host::{
    auth,
    cancel::{self, Signals},
    client::Admit,
    clock::{Clock, Wake},
    config::{self, Config, Paths},
    file,
    http::Client,
    mcp::{Failure as McpFailure, Launch, Servers},
    output, session,
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    io::Write,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

type Handler = fn(&Invocation<'_>, &mut dyn Write) -> Result<u8>;
/// Each command's words, usage, what it is for in one line, and its handler.
/// The usage is also the grammar:
/// every `--name` is an option and takes the value named after it in
/// capitals, `A|B` for a value of either kind. A bare option is required;
/// `(a | b)` takes exactly one of its options and `[a | b]` at most one.
/// Capitals after no option are values in that order, `[A]` an optional one;
/// after `--`, every argument is a value.
const SPECS: &[(&str, &str, &str, Handler)] = &[
    (
        "",
        "[--config FILE] [--session ID|DIR] [--prompt TEXT | --prompt-file FILE] [--profile NAME] [--model ID] [--effort VALUE] [--name TEXT] [--auto]",
        "open the terminal UI in a new session, or in the one --session names",
        tui,
    ),
    (
        "run",
        "[--config FILE] --session ID|DIR (--prompt TEXT | --prompt-file FILE) [--profile NAME] [--model ID] [--effort VALUE] [--name TEXT] [--auto] [--json]",
        "send one message and print the reply, then stop at the first approval",
        headless,
    ),
    (
        "status",
        "[--config FILE] --session ID|DIR",
        "print a live-session snapshot and an exact busy target as JSON",
        control::status,
    ),
    (
        "send",
        "[--config FILE] --target TOKEN (--prompt TEXT | --prompt-file FILE)",
        "queue text to the observed run and print its admission receipt as JSON",
        control::send,
    ),
    (
        "cancel",
        "[--config FILE] --target TOKEN",
        "request cancellation of the observed run and print JSON",
        control::cancel,
    ),
    (
        "serve",
        "[--config FILE] [--session ID|DIR] [--profile NAME] [--model ID] [--effort VALUE] [--name TEXT] [--auto] [--bind ADDR] [--port N] [--socket PATH] [--origin URL]",
        "print a private startup link and keep browser or phone entry available",
        serve,
    ),
    (
        "policy check",
        "[--config FILE] [--profile NAME] TOOL TEXT",
        "say which rule decides one call: shell, mcp, or agent",
        check,
    ),
    (
        "mcp tools",
        "[--config FILE] [SERVER]",
        "list each MCP tool and its state per profile",
        tools,
    ),
    (
        "auth login",
        "[--auth-dir DIR] [--config FILE]",
        "sign in, and keep what the providers need",
        login,
    ),
    (
        "auth token",
        "[--auth-dir DIR] [--config FILE]",
        "print the stored access token; exit 5 when only a new login helps",
        token,
    ),
    (
        "init",
        "[--config FILE] [--force]",
        "write the default config",
        init,
    ),
    (
        "config show",
        "[--config FILE] [--profile NAME]",
        "print the config that applies",
        show,
    ),
    (
        "config help",
        "",
        "print the manual: every config field and what it accepts",
        manual,
    ),
    (
        "config default",
        "",
        "print the built-in config `lh init` writes",
        default_config,
    ),
];
/// The groups of a usage line: whether one option is required, and each
/// option's name and whether it takes a value.
fn groups(usage: &str) -> Vec<(bool, Vec<(&str, bool)>)> {
    let (mut groups, mut inside) = (Vec::new(), false);
    let mut tokens = usage.split(' ').peekable();
    while let Some(token) = tokens.next() {
        let word = token.trim_start_matches(['[', '(']);
        let bare = word.trim_end_matches([']', ')']);
        let (opened, closed) = (word.len() < token.len(), bare.len() < word.len());
        if !inside && (opened || bare.starts_with("--")) {
            groups.push((!token.starts_with('['), Vec::new()));
        }
        if let (Some(name), Some((_, options))) = (bare.strip_prefix("--"), groups.last_mut()) {
            let valued = !closed
                && tokens.peek().is_some_and(|next| {
                    let next = next.trim_end_matches([']', ')']);
                    !next.is_empty() && next.bytes().all(|b| b.is_ascii_uppercase() || b == b'|')
                });
            options.push((name, valued));
        }
        inside = (inside || opened) && !closed;
    }
    groups
}
/// The values of a usage line that follow no option, and whether each is
/// required.
fn positionals(usage: &str) -> Vec<(&str, bool)> {
    let tokens: Vec<&str> = usage.split(' ').collect();
    let option = |token: &str| token.trim_start_matches(['[', '(']).starts_with("--");
    (tokens.iter().enumerate())
        .filter_map(|(at, token)| {
            let bare = token.trim_matches(['[', ']', '(', ')']);
            let capitals = !bare.is_empty() && bare.bytes().all(|b| b.is_ascii_uppercase());
            let value = at > 0 && option(tokens[at - 1]);
            (capitals && !value).then_some((bare, !token.starts_with('[')))
        })
        .collect()
}
struct Invocation<'a> {
    spec: &'static (&'static str, &'static str, &'static str, Handler),
    options: BTreeMap<&'a str, &'a str>,
    /// The values that follow no option, in order.
    values: Vec<&'a str>,
}
impl<'a> Invocation<'a> {
    fn get(&self, key: &str) -> Option<&'a str> {
        self.options.get(key).copied()
    }
    fn has(&self, key: &str) -> bool {
        self.options.contains_key(key)
    }
    /// The usage groups, then the values the usage line cannot express.
    fn valid(&self, groups: &[(bool, Vec<(&str, bool)>)]) -> bool {
        let given = |options: &[(&str, bool)]| options.iter().filter(|o| self.has(o.0)).count();
        (groups.iter())
            .all(|(required, options)| matches!((given(options), required), (1, _) | (0, false)))
            && (self.get("model")).is_none_or(|model| text::valid(model, 256))
            && (self.get("effort")).is_none_or(|effort| Effort::parse(effort).is_some())
            // Where `serve` listens: an address, and a port.
            && (self.get("bind")).is_none_or(|bind| bind.parse::<IpAddr>().is_ok())
            && (self.get("port")).is_none_or(|port| port.parse::<u16>().is_ok())
            && (self.has("socket") == self.has("origin"))
            && !(self.has("socket") && (self.has("bind") || self.has("port")))
            // A session that is not a path is an id under the sessions root.
            && (self.get("session")).is_none_or(|s| is_path(s) || session::id::valid_id(s))
            // The UI's stdin is its keyboard.
            && !(self.spec.0.is_empty() && self.get("prompt-file") == Some("-"))
            // A name is a label shown as written, like a profile name; an
            // empty one clears it, which `--name ""` cannot.
            && (self.get("name")).is_none_or(text::valid_label)
    }
}
/// The command whose words start `args`. Bare options open the UI.
fn spec(args: &[String]) -> Option<&'static (&'static str, &'static str, &'static str, Handler)> {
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
fn parse(args: &[String]) -> Result<Invocation<'_>> {
    let invalid = || Error::new(Error::INVALID_INVOCATION);
    if args.len() > 32 {
        return Err(invalid());
    }
    let spec = spec(args).ok_or_else(invalid)?;
    let mut rest = &args[spec.0.split_whitespace().count()..];
    let mut invocation = Invocation {
        spec,
        options: BTreeMap::new(),
        values: Vec::new(),
    };
    let groups = groups(spec.1);
    let options = groups.iter().flat_map(|(_, options)| options);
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
            if invocation.values.len() == positionals.len() {
                return Err(invalid());
            }
            invocation.values.push(arg);
            rest = tail;
            continue;
        }
        let &(name, valued) = (arg.strip_prefix("--"))
            .and_then(|name| options.clone().find(|option| option.0 == name))
            .ok_or_else(invalid)?;
        let (value, tail) = match (valued, tail.split_first()) {
            (false, _) => ("", tail),
            (true, Some((value, tail))) if !value.is_empty() => (value.as_str(), tail),
            (true, _) => return Err(invalid()),
        };
        if invocation.options.insert(name, value).is_some() {
            return Err(invalid());
        }
        rest = tail;
    }
    let required = positionals.iter().filter(|(_, required)| *required).count();
    if !invocation.valid(&groups) || invocation.values.len() < required {
        return Err(invalid());
    }
    Ok(invocation)
}
/// The facts the help text adds to the commands: what a reader needs before
/// the first one, and where the rest is.
const NOTES: &[&str] = &[
    "Bare lh opens the terminal UI in a new session; --session resumes one, by \
     id or by a path that starts with /, ./, ../ or ~/.",
    "run sends one message through the shared authority and stops at the \
     first approval; a busy session is refused. --prompt-file - reads stdin.",
    "status, send and cancel control existing local sessions only. Pass the \
     opaque busy target from status unchanged to send or cancel; stale targets \
     refuse, never start work. Receipts are memory-only, not task completion.",
    "Views of one session share its execution, queued input, approvals and \
     cancellation, through one private local runtime. Closing a view does \
     not cancel accepted work.",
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
    "A session keeps its launcher and host directory, and needs format 10: \
     older logs are not converted.",
];
/// The row above the commands, and the row that says where the rest of the
/// reference is: both wrapped with the prose they are.
const TITLE: &str = "lh — lever harness: streaming inference, rule-checked commands, private logs";
const DETAILS: &str = "lh config help covers every config field. The policy, \
     sessions, and the browser and phone entry are in USAGE.md.";
/// The flags that are not commands: what each does, as the help text and the
/// page both list it.
const FLAGS: &[(&str, &str)] = &[
    ("lh --help", "print this text"),
    ("lh --version", "print the program's name and version"),
    ("lh --man", "print this manual as a man page"),
];
/// The column the help text wraps at, and what sets its rows apart: a
/// command's usage continues under its own words, what it does under those,
/// and a note's continuation under its text.
const HELP_WIDTH: usize = 78;
const DESCRIPTION_INDENT: &str = "    ";
const NOTE_INDENT: &str = "  ";

/// The words a command's row opens with: its own, then a space before the
/// usage when it has one, so a command with no options ends its words.
fn row_lead(words: &str, usage: &str) -> String {
    let space = if words.is_empty() || usage.is_empty() {
        ""
    } else {
        " "
    };
    format!("  lh {words}{space}")
}

/// What `--help` prints: every command with its usage line, which is also the
/// grammar, a one-line description of each, and the notes a reader needs first.
fn help(out: &mut dyn Write) -> Result<()> {
    for row in wrap(TITLE, HELP_WIDTH) {
        writeln!(out, "{row}")?;
    }
    writeln!(out, "\ncommands:")?;
    for (words, usage, what, _) in SPECS {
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
    writeln!(out)?;
    for row in wrap(DETAILS, HELP_WIDTH) {
        writeln!(out, "{row}")?;
    }
    out.flush()?;
    Ok(())
}
/// What `--man` prints: one page, the one `man lh` shows, with the commands,
/// the notes they need, and the config manual below them. Its prose is never
/// wrapped here: a page wraps for the width whoever reads it has.
fn man_page(out: &mut dyn Write) -> Result<()> {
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
    // The keys and the `/` commands, from the help the views show.
    writeln!(out, ".SH KEYS AND COMMANDS")?;
    for line in lh_core::command::HELP.lines() {
        match line.split_once("  ") {
            Some((name, what)) => {
                writeln!(out, ".IP \"{}\" 2\n{}", roff::text(name), roff::text(what))?;
            }
            None => writeln!(out, ".SS {}", roff::text(line))?,
        }
    }
    out.write_all(lh_config::manual::man().as_bytes())?;
    out.flush()?;
    Ok(())
}
/// One command or flag as a page entry: its words on the tag line, the usage
/// it takes, then what it does.
fn entry(out: &mut dyn Write, words: &str, usage: &str, what: &str) -> Result<()> {
    writeln!(out, ".TP")?;
    writeln!(out, ".B \"{}\"", roff::text(words))?;
    if !usage.is_empty() {
        writeln!(out, "{}", roff::text(usage))?;
        writeln!(out, ".br")?;
    }
    writeln!(out, "{}", roff::inline(what))?;
    Ok(())
}

/// The narrowest a help row of prose gets, however narrow the screen the text
/// is read on: the text wraps for the reader, never for the writer.
const COMPACT: usize = 20;

/// `text` broken at its spaces into rows of at most `width` columns. A word
/// wider than a row keeps a row of its own; every help word is one cell.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut rows = vec![String::new()];
    let mut used = 0;
    for unit in units(text) {
        // A unit wider than the whole row, a long option and its value, is
        // broken after all: the row has to fit.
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
/// unit however many words it holds, so a usage line never breaks between an
/// option and the value it takes.
fn units(text: &str) -> Vec<String> {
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
pub fn main() -> u8 {
    // The config named, for a hint that reopens the session.
    let mut config = None;
    let result = (|| {
        let raw: Vec<_> = std::env::args_os().skip(1).collect();
        // Private host paths are Unix bytes; do not force a state root through
        // the ordinary user-facing UTF-8 command grammar.
        if let [command, option, root] = raw.as_slice()
            && command == "__runtime"
            && option == "--root"
        {
            crate::runtime::main(Path::new(root))?;
            return Ok(0);
        }
        let args = raw
            .into_iter()
            .map(|a| {
                a.into_string()
                    .map_err(|_| Error::new(Error::INVALID_INVOCATION))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut out = output::Stdout::new()?;
        match args.as_slice() {
            [arg] if arg == "--help" => help(&mut out).map(|()| 0),
            [arg] if arg == "--man" => man_page(&mut out).map(|()| 0),
            [arg] if arg == "--version" => {
                writeln!(out, "{}", lh_host::NAME)?;
                Ok(0)
            }
            _ => {
                let invocation = parse(&args)?;
                config = invocation.get("config").map(str::to_owned);
                (invocation.spec.3)(&invocation, &mut out)
            }
        }
    })();
    result.unwrap_or_else(|error| failure(error, config.as_deref()))
}
/// The prompt from `--prompt` or `--prompt-file`, where `-` is stdin, if any.
fn prompt(invocation: &Invocation<'_>) -> Result<Option<String>> {
    let limit = lh_core::conversation::PROMPT_LIMIT;
    let bytes = match (invocation.get("prompt"), invocation.get("prompt-file")) {
        (Some(prompt), _) => prompt.as_bytes().to_vec(),
        (_, Some("-")) => file::read_all(std::io::stdin().lock(), limit)?,
        (_, Some(path)) => file::read(Path::new(path), limit)?.into_bytes(),
        _ => return Ok(None),
    };
    if bytes.len() > limit {
        return Err(Error::new("InvalidPrompt"));
    }
    let text = String::from_utf8(bytes).map_err(|_| Error::new("InvalidUtf8"))?;
    if text.trim().is_empty() {
        return Err(Error::new("InvalidPrompt"));
    }
    Ok(Some(text))
}
/// One turn, and whether its `done` record was printed.
fn run(
    invocation: &Invocation<'_>,
    out: &mut dyn Write,
    json: bool,
) -> (Result<Record>, bool, bool) {
    let (mut done, mut may_run) = (false, false);
    let result = turn_once(invocation, out, json, &mut done, &mut may_run);
    (result, done, may_run)
}
fn turn_once(
    invocation: &Invocation<'_>,
    out: &mut dyn Write,
    json: bool,
    done: &mut bool,
    may_run: &mut bool,
) -> Result<Record> {
    // Stdin remains under ordinary signal behavior until we own actual work.
    let prompt = prompt(invocation)?.expect("required by grammar");
    let _signals = Signals::install()?;
    let path = session(invocation)?.expect("required by grammar");
    let sessions = Paths::discover()?.sessions;
    let cfg = load(&config_path(invocation)?, &path, invocation)?;
    // Text mode: the final reply on stdout once the turn ends, anything the
    // caller must act on as JSON lines on stderr. A reply that calls tools is
    // progress, and a compaction's summary is not the answer.
    let (mut compacting, mut answer) = (false, String::new());
    let mut completed = None;
    let mut emit = |event: Event| -> Result<()> {
        if let Event::Record(record @ Record::Done { .. }) = &event {
            *done = true;
            completed = Some(record.clone());
        }
        if json {
            return output::json(out, &event);
        }
        match &event {
            Event::Compacting => compacting = true,
            Event::Compacted { .. } => compacting = false,
            Event::Record(Record::Message { message }) if !compacting => {
                match message.role == Role::Assistant && message.tool_calls.is_empty() {
                    true => answer += message.content.as_deref().unwrap_or_default(),
                    false => answer.clear(),
                }
            }
            _ => {}
        }
        match &event {
            Event::Warning { .. }
            | Event::Compacted {
                failure: Failure { error: Some(_), .. },
                ..
            }
            | Event::Record(Record::Attempt(Attempt { error: Some(_), .. })) => {
                output::json(&mut std::io::stderr(), &event)
            }
            Event::Record(Record::Policy(PolicyRecord {
                decision: Some(Action::Ask),
                approval: None,
                ..
            })) => output::json(&mut std::io::stderr(), &event),
            _ => Ok(()),
        }
    };
    let seen = match session::follow(&path, &cancel::CANCELLED) {
        Ok((_, tail)) => tail.bytes(),
        Err(error) if error.name() == Error::FILE_NOT_FOUND => 0,
        Err(error) => return Err(error),
    };
    let client = lh_host::client::Client::open(
        &cfg,
        &path,
        &sessions,
        None,
        Clock::from_env(),
        crate::runtime::START,
    )?;
    let admission = match client.admit(Admit {
        task: Task::Prompt(prompt),
        seen: Some(seen),
        expected: None,
        scripted: true,
        name: invocation.get("name").map(str::to_owned),
    }) {
        Ok(admission) => {
            *may_run = true;
            admission
        }
        Err(error) => {
            *may_run = error.class() == Class::Uncertain;
            return Err(error);
        }
    };
    let (failure, own_returned) = follow_scripted(&client, &path, &admission, &mut emit)?;
    if let Some(record) = failure_done(&failure) {
        emit(Event::Record(record))?;
    }
    let diagnostic = failure.diagnostic;
    let completed = completed.ok_or(Error::new(Error::RUNTIME_PROTOCOL))?;
    let Record::Done { outcome, error, .. } = &completed else {
        return Err(Error::new(Error::RUNTIME_PROTOCOL));
    };
    if error.is_some() {
        remote_failure(&completed, diagnostic.as_ref(), invocation.get("config"))?;
    }
    if !json && error.is_none() {
        // Escaped only for a terminal: a pipe or file gets the reply's
        // bytes, which no escape sequence can reach a screen through.
        match std::io::IsTerminal::is_terminal(&std::io::stdout()) {
            true => output::text(out, &answer)?,
            false => out.write_all(answer.as_bytes())?,
        }
        writeln!(out)?;
        out.flush()?;
        if *outcome == Some(Outcome::ApprovalRequired) {
            writeln!(std::io::stderr(), "lh: approval_required")?;
        }
    }
    if let Some(through) = own_returned {
        // The one-shot caller owns its prompt and has received its definite
        // outcome/error. Uncertain transport/output detach never gets here.
        client.acknowledge(through)?;
    }
    Ok(completed)
}
/// Durable records use their exact published interval, not lossy replay.
/// Only transient events from this admission's run are replayed. A closed
/// output detaches; an explicit INT/TERM requests this exact run's cancel.
fn follow_scripted(
    client: &lh_host::client::Client,
    path: &Path,
    admission: &lh_host::client::Admission,
    emit: &mut dyn FnMut(Event) -> Result<()>,
) -> Result<(crate::runtime::Failure, Option<u64>)> {
    let mut tail = session::follow::Tail::scripted(path, admission.log_end.unwrap_or(0));
    let mut bootstrap = admission.log_end.unwrap_or(0) == 0;
    let run = admission.receipt.run;
    let clock = Clock::default();
    let mut stopping = None;
    let mut own_returned = None;
    // Lines the answer's log length did not cover yet, in file order.
    let mut held = std::collections::VecDeque::new();
    // The run's live file is named for the authority that writes it, which is
    // the one this connection greeted.
    let live_name = lh_core::live::file_name(&client.incarnation, run);
    let mut live = None;
    let _nudge = Nudge::start(client)?;
    // The session's version this caller has read through.
    let mut since = 0;
    let result = (|| loop {
        if cancel::check(&cancel::CANCELLED).is_err() {
            if !cancel::requested() {
                return Err(Error::new("Detached"));
            }
            if stopping.is_none() {
                let _ = client.stop(run);
                stopping = Some(clock.now() + Duration::from_secs(5));
            }
            if stopping.is_some_and(|end| clock.now() >= end) {
                return Err(Error::new(Error::CANCELLED));
            }
        }
        // What no file holds, whole: the run, the end it reported, the
        // warnings, and the input sent back to this one-shot caller, once
        // the session changes.
        let status;
        (since, status) = client.watch(since, false)?;
        for (_, content) in status.warnings {
            emit(Event::Warning { content })?;
        }
        for returned in &status.returned {
            if returned.receipt == admission.receipt {
                own_returned = Some(returned.sequence);
            }
        }
        // This connection's own run end: no later run of another view hides it.
        let finished = status
            .ended
            .clone()
            .filter(|failure| failure.run == run && status.busy != Some(run));
        // What a turn reports comes from its live file, at the log length each
        // line stood at, so the durable records it followed come first. Only
        // what this answer covers is read: a line beyond it waits for the log
        // length that makes every warning before it visible.
        let end = status.seen.unwrap_or_else(|| tail.bytes());
        let closed = scripted_live(
            &mut live,
            path,
            &live_name,
            &mut tail,
            &mut bootstrap,
            Some(end),
            &mut held,
            &client.incarnation,
            run,
            emit,
        )?;
        if let Some(finished) = finished {
            // The turn writes `turn_end` before it is published: read to the
            // end, taking a length that covers the line still waiting.
            flush_scripted(
                client,
                path,
                &live_name,
                &mut live,
                &mut tail,
                &mut bootstrap,
                &mut held,
                &client.incarnation,
                run,
                &clock,
                &mut since,
                emit,
            )?;
            return Ok((finished, own_returned));
        }
        let _ = closed;
        if status.busy != Some(run) {
            // The authority no longer runs this turn and does not name its
            // end: this process never saw it finish.
            return Err(Error::new("RuntimeResultLost"));
        }
        if let Some(end) = status.seen {
            scripted_records(&mut tail, end, &mut bootstrap, emit)?;
        }
    })();
    if result.is_err() && cancel::requested() {
        // Output backpressure can notice the signal before the loop does.
        // Do not retry input; cancel only the accepted run, then boundedly
        // wait without writing to a slow or closed output.
        let _ = client.stop(run);
        let end = clock.now() + Duration::from_secs(5);
        while clock.now() < end {
            match client.watch(since, false) {
                Ok((_, status)) if status.ended.as_ref().is_some_and(|end| end.run == run) => break,
                Ok((version, _)) => since = version,
                Err(_) => break,
            }
        }
    }
    result
}
/// The Done a turn could not write: a preflight refusal or an unwind leaves
/// the log without one, and the caller still needs the outcome and the error.
fn failure_done(failure: &crate::runtime::Failure) -> Option<Record> {
    if failure.recorded {
        return None;
    }
    failure.done.clone().or_else(|| {
        Some(Record::Done {
            outcome: failure.outcome,
            error: failure.error.clone(),
            detail: None,
            at: None,
            ms: 0,
            at_ms: None,
        })
    })
}
/// Emit the live file's lines in log order: the durable records up to each
/// line's `at`, then the line itself. A line past `cutoff` waits, unread this
/// round, for the log length that covers it: a warning raised before that
/// length reaches the stream before it, so the two sources stay in order.
/// Returns true when the file says the turn ended.
#[allow(clippy::too_many_arguments)]
fn scripted_live(
    live: &mut Option<session::live::Reader>,
    path: &Path,
    name: &str,
    tail: &mut session::follow::Tail,
    bootstrap: &mut bool,
    cutoff: Option<u64>,
    held: &mut std::collections::VecDeque<session::live::Line>,
    incarnation: &str,
    run: u64,
    emit: &mut dyn FnMut(Event) -> Result<()>,
) -> Result<bool> {
    if live.is_none() {
        // No session directory yet: a turn that never began has nothing to
        // follow, and that is not a failure.
        let Some(dir) = file::missing(file::Directory::open(path))? else {
            return Ok(false);
        };
        *live = session::live::Reader::open(&dir, name)?;
    }
    let Some(reader) = live.as_mut() else {
        return Ok(false);
    };
    let Some(lines) = reader.read()? else {
        // The turn dropped the text it had streamed: the file shrank under
        // this reader, so what it held is gone.
        reader.resync()?;
        return Ok(true);
    };
    held.extend(lines.into_iter().map(|(_, line)| line));
    let mut closed = false;
    while let Some(line) = held.front() {
        if cutoff.is_some_and(|cutoff| line.at > cutoff) {
            break;
        }
        let line = held.pop_front().expect("a line waits");
        if line.run != run {
            continue;
        }
        if line.at > tail.bytes() {
            scripted_records(tail, line.at, bootstrap, emit)?;
        }
        if let Some(event) = crate::turn::event(&line.kind, incarnation, run) {
            emit(event)?;
        }
        if line.kind.ends() {
            closed = true;
            break;
        }
    }
    Ok(closed)
}
/// Emit the turn's last lines. The log length that covers a line may be one
/// poll behind the file, and each poll carries the warnings raised at it, so
/// the reader keeps asking until nothing waits.
#[allow(clippy::too_many_arguments)]
fn flush_scripted(
    client: &lh_host::client::Client,
    path: &Path,
    name: &str,
    live: &mut Option<session::live::Reader>,
    tail: &mut session::follow::Tail,
    bootstrap: &mut bool,
    held: &mut std::collections::VecDeque<session::live::Line>,
    incarnation: &str,
    run: u64,
    clock: &Clock,
    since: &mut u64,
    emit: &mut dyn FnMut(Event) -> Result<()>,
) -> Result<()> {
    let end = clock.now() + Duration::from_secs(5);
    // What stands now first; then each change, until nothing waits.
    let mut status = client.status(false)?;
    loop {
        for (_, content) in std::mem::take(&mut status.warnings) {
            emit(Event::Warning { content })?;
        }
        let cutoff = status.seen.unwrap_or_else(|| tail.bytes());
        scripted_live(
            live,
            path,
            name,
            tail,
            bootstrap,
            Some(cutoff),
            held,
            incarnation,
            run,
            emit,
        )?;
        if held.is_empty() {
            // The durable records the waiting lines put in order, and the
            // turn's own `Done`, which no live line need have followed.
            if let Some(end) = status.seen {
                scripted_records(tail, end, bootstrap, emit)?;
            }
            return Ok(());
        }
        if clock.now() >= end {
            return Err(Error::new("RuntimeResultLost"));
        }
        (*since, status) = client.watch(*since, false)?;
    }
}
/// While a one-shot caller follows its run, a caught signal answers its
/// watch at once, and again each second while the stop takes effect, so the
/// caller's own deadlines are kept.
struct Nudge {
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    wake: std::sync::Arc<Wake>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Nudge {
    fn start(client: &lh_host::client::Client) -> Result<Self> {
        let wake = Wake::new()?;
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (client, waker, ended) = (client.clone(), wake.clone(), done.clone());
        let thread = std::thread::Builder::new()
            .name("follow-signal".into())
            .spawn(move || {
                let over = || ended.load(std::sync::atomic::Ordering::Acquire);
                while !over() {
                    let stopping = cancel::check(&cancel::CANCELLED).is_err();
                    if stopping {
                        let _ = client.wake();
                    }
                    waker.wait(None, stopping.then_some(Duration::from_secs(1)));
                }
            })?;
        cancel::wake_on_signal(wake.fd());
        Ok(Self {
            done,
            wake,
            thread: Some(thread),
        })
    }
}
impl Drop for Nudge {
    fn drop(&mut self) {
        cancel::wake_on_signal(-1);
        (self.done).store(true, std::sync::atomic::Ordering::Release);
        self.wake.poke();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
fn scripted_records(
    tail: &mut session::follow::Tail,
    end: u64,
    bootstrap: &mut bool,
    emit: &mut dyn FnMut(Event) -> Result<()>,
) -> Result<()> {
    while tail.bytes() < end {
        let before = tail.bytes();
        let records = tail
            .read_through(end)?
            .ok_or(Error::new("SessionChanged"))?;
        for (_, record) in records.records {
            if *bootstrap {
                *bootstrap = false;
                // Session::start stores its initial frame without emitting
                // it. Keep the public JSON stream byte-compatible with that
                // contract; later recorded frame changes remain visible.
                if matches!(record, Record::Frame(_)) {
                    continue;
                }
            }
            emit(Event::Record(record))?;
        }
        if tail.bytes() == before {
            return Err(Error::new("SessionChanged"));
        }
    }
    Ok(())
}
/// The configuration for a turn in `session`, with the invocation's profile,
/// model, and effort. A new session takes the strict selection: scripts need
/// the same profile on every run.
fn load(path: &Path, session: &Path, invocation: &Invocation<'_>) -> Result<Config> {
    let profile = invocation.get("profile");
    match missing(turn::resume(path, session, profile, true), path, invocation)? {
        Some(cfg) => applied(cfg, session, invocation),
        None => apply(
            missing(Config::load(path, profile), path, invocation),
            invocation,
        ),
    }
}
/// `cfg` continuing `session`. Given `--profile`, `--model`, or `--effort`,
/// the user chose what the model sees: the session records it, and stderr
/// says what that does to the provider's cache.
fn applied(cfg: Config, session: &Path, invocation: &Invocation<'_>) -> Result<Config> {
    let cfg = apply(Ok(cfg), invocation)?;
    if ["profile", "model", "effort"]
        .iter()
        .any(|option| invocation.has(option))
    {
        // An incompatible authority must refuse before this client appends
        // an explicit frame change, not only when the turn is submitted.
        let sessions = Paths::discover()?.sessions;
        let _authority = lh_host::client::Client::open(
            &cfg,
            session,
            &sessions,
            None,
            Clock::from_env(),
            crate::runtime::START,
        )?;
        if let Some(note) = turn::apply(&cfg, session, &cancel::CANCELLED)? {
            let _ = writeln!(std::io::stderr(), "lh: profile {}: {note}", cfg.name);
        }
    }
    Ok(cfg)
}
/// The file `--config` names, else the default one the UI uses.
fn config_path(invocation: &Invocation<'_>) -> Result<PathBuf> {
    match invocation.get("config") {
        Some(path) => file::absolute(Path::new(path)),
        None => Ok(Paths::discover()?.config),
    }
}
/// A missing default config is a setup step, not a typo: say how to make one.
/// Another file that is missing keeps its own error.
fn missing<T>(loaded: Result<T>, path: &Path, invocation: &Invocation<'_>) -> Result<T> {
    match loaded {
        Err(error)
            if error.name() == Error::FILE_NOT_FOUND
                && !invocation.has("config")
                && !path.exists() =>
        {
            let hint = format!(
                "lh: no config at {}; create one with: lh init\n",
                path.display()
            );
            output::text(&mut std::io::stderr(), &hint)?;
            Err(Error::new("MissingConfiguration"))
        }
        result => result,
    }
}
/// The UI's configuration for a new session. The newest readable session's
/// effort fills in when none is given and the profile offers it.
fn start(path: &Path, paths: &Paths, invocation: &Invocation<'_>) -> Result<Config> {
    let newest = session::list::inventory(&paths.sessions, 16).ok();
    let last = newest.and_then(|list| list.entries.into_iter().find_map(|e| e.settings));
    let cfg = Config::load(path, invocation.get("profile"));
    let mut cfg = apply(missing(cfg, path, invocation), invocation)?;
    if let Some(effort) = last.and_then(|settings| settings.effort)
        && invocation.get("effort").is_none()
        && cfg.efforts().contains(&effort)
    {
        cfg.set_effort(effort)?;
    }
    Ok(cfg)
}
/// The invocation's `--model` and `--effort` over the loaded profile, and
/// its `--auto`, which no profile or config edit can turn on.
fn apply(cfg: Result<Config>, invocation: &Invocation<'_>) -> Result<Config> {
    let mut cfg = cfg?;
    cfg.auto = invocation.has("auto");
    if let Some(model) = invocation.get("model") {
        cfg.profile.model = model.into();
    }
    if let Some(effort) = invocation.get("effort").and_then(Effort::parse) {
        cfg.set_effort(effort)?;
    }
    Ok(cfg)
}
/// The error's name and the facts that locate it; with `LH_DEBUG` set, also
/// where in lh it was made.
fn failure(error: Error, config: Option<&str>) -> u8 {
    let debug = std::env::var_os("LH_DEBUG").is_some();
    let _ = writeln!(std::io::stderr(), "lh: {}", error.report(debug));
    for fact in error.facts() {
        if let Fact::Files(dir) = fact {
            let _ = files_hint(dir, config);
        }
    }
    if cancel::check(&cancel::CANCELLED).is_err() {
        return 130;
    }
    error.class().exit_code()
}
fn files_hint(dir: &Path, config: Option<&str>) -> Result<()> {
    let quote = text::shell_word;
    let config = config
        .map(|path| format!("--config {} ", quote(path)))
        .unwrap_or_default();
    let dir = quote(&dir.to_string_lossy());
    output::text(
        &mut std::io::stderr(),
        &format!(
            "lh: the conversation holds files: open it with `lh {config}--session {dir}` and remove them with Esc\n"
        ),
    )
}
fn remote_failure(
    record: &Record,
    diagnostic: Option<&crate::runtime::Diagnostic>,
    config: Option<&str>,
) -> Result<()> {
    let Record::Done {
        error: Some(error),
        detail,
        at,
        ..
    } = record
    else {
        return Ok(());
    };
    let report = diagnostic
        .map(|value| value.report.as_str())
        .or(detail.as_deref())
        .unwrap_or(error);
    let mut report = format!("lh: {report}");
    if std::env::var_os("LH_DEBUG").is_some()
        && let Some(at) = at
    {
        report.push_str(&format!("\n  at: {at}"));
    }
    output::text(&mut std::io::stderr(), &(report + "\n"))?;
    if let Some(files) = diagnostic.and_then(|value| value.files.as_ref()) {
        use std::os::unix::ffi::OsStringExt;
        files_hint(
            &PathBuf::from(std::ffi::OsString::from_vec(files.clone())),
            config,
        )?;
    }
    Ok(())
}
fn tui(invocation: &Invocation<'_>, _: &mut dyn Write) -> Result<u8> {
    ui::require_terminal()?;
    // Read before anything is recorded: a prompt that cannot be read
    // changes nothing.
    let prompt = prompt(invocation)?;
    let paths = Paths::discover()?;
    let path = config_path(invocation)?;
    let session = session(invocation)?;
    let profile = invocation.get("profile");
    let resumed = match &session {
        Some(session) => missing(
            turn::resume(&path, session, profile, false),
            &path,
            invocation,
        )?,
        None => None,
    };
    let cfg = match (resumed, &session) {
        (Some(cfg), Some(session)) => applied(cfg, session, invocation)?,
        _ => start(&path, &paths, invocation)?,
    };
    let _signals = Signals::install()?;
    let name = invocation.get("name").map(str::to_owned);
    let clock = Clock::from_env();
    ui::run(cfg, &path, &paths, session.as_deref(), name, prompt, clock)?;
    Ok(0)
}
/// The session `--session` names, if any: a directory when the value is a
/// path, else the id of one under the sessions root.
fn session(invocation: &Invocation<'_>) -> Result<Option<PathBuf>> {
    let Some(argument) = invocation.get("session") else {
        return Ok(None);
    };
    let sessions = match is_path(argument) {
        true => PathBuf::new(),
        false => Paths::discover()?.sessions,
    };
    session::id::locate(&sessions, argument).map(Some)
}
/// Whether a `--session` value is a directory: it starts with `/`, `./`,
/// `../` or `~/`. Anything else, even `PARENT/NAME`, is an id.
fn is_path(session: &str) -> bool {
    ["/", "./", "../", "~/"]
        .iter()
        .any(|start| session.starts_with(start))
}
/// A client with the proxy and CA of `--config`, else of the default config.
/// A login may come before `lh init` or with no home directory: then there
/// is no default config, and the client has neither.
fn client(invocation: &Invocation<'_>) -> Result<Client> {
    let file = match invocation.get("config") {
        Some(path) => Some(Config::file(Path::new(path))?),
        None => match Paths::discover() {
            Ok(paths) if paths.config.try_exists()? => Some(Config::file(&paths.config)?),
            _ => None,
        },
    };
    let (ca, proxy_env) = file.map_or((None, false), |f| (f.ca_file, f.proxy_env));
    Client::new(ca.as_deref(), proxy_env, Clock::from_env())
}
/// The login `--auth-dir` names, else the default one.
fn auth_dir(invocation: &Invocation<'_>) -> Result<PathBuf> {
    match invocation.get("auth-dir") {
        Some(dir) => Ok(dir.into()),
        None => Ok(Paths::discover()?.auth),
    }
}
/// `auth token`: a fresh ChatGPT access token, for `api_key_command`. Exit
/// `auth::RELOGIN` when only a new login helps.
fn token(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let _signals = Signals::install()?;
    let dir = auth_dir(invocation)?;
    let token = match auth::chatgpt::credential(&client(invocation)?, &dir, &cancel::CANCELLED) {
        Err(error) if auth::chatgpt::relogin(&error) => {
            failure(error, invocation.get("config"));
            return Ok(auth::RELOGIN);
        }
        token => token?,
    };
    writeln!(out, "{token}")?;
    out.flush()?;
    Ok(0)
}
fn login(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let _signals = Signals::install()?;
    auth::chatgpt::login(
        &client(invocation)?,
        &auth_dir(invocation)?,
        out,
        &cancel::CANCELLED,
    )?;
    Ok(0)
}
/// `run`: exit 0 when done, 4 when a call awaits approval.
fn headless(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let json = invocation.has("json");
    let (result, done, may_run) = run(invocation, out, json);
    if json
        && !done
        && let Err(error) = &result
    {
        if may_run {
            output::json(
                out,
                &Event::Warning {
                    content: format!(
                        "{}: view detached; shared work may still run. Inspect the session before retrying.",
                        error.name()
                    ),
                },
            )?;
        } else {
            output::json(out, &Event::Record(Record::done(&Err(error.clone()), 0)))?;
        }
    }
    let Record::Done { outcome, error, .. } = result? else {
        return Err(Error::new(Error::RUNTIME_PROTOCOL));
    };
    if let Some(error) = error {
        return Ok(match cancel::check(&cancel::CANCELLED) {
            Err(_) => 130,
            Ok(()) => Class::of(&error).exit_code(),
        });
    }
    Ok(match outcome.ok_or(Error::new(Error::RUNTIME_PROTOCOL))? {
        Outcome::ApprovalRequired => 4,
        Outcome::Completed => 0,
    })
}
/// `serve`: persistent browser entry. TCP stays loopback-only; protected
/// ingress uses a private Unix socket and an explicit HTTPS origin.
fn serve(invocation: &Invocation<'_>, _: &mut dyn Write) -> Result<u8> {
    // Validate/acquire either ingress before any persistent session change.
    enum Ingress {
        Local(crate::serve::Local),
        Private(crate::serve::Private),
    }
    let paths = Paths::discover()?;
    let ingress = match (invocation.get("socket"), invocation.get("origin")) {
        (Some(socket), Some(origin)) => {
            Ingress::Private(crate::serve::Private::bind(Path::new(socket), origin)?)
        }
        _ => Ingress::Local(crate::serve::Local::bind(
            paths.sessions.parent().ok_or(Error::new("InvalidPath"))?,
            bind(invocation)?,
        )?),
    };
    let path = config_path(invocation)?;
    let session = session(invocation)?;
    let resumed = match &session {
        Some(session) => missing(
            turn::resume(&path, session, invocation.get("profile"), false),
            &path,
            invocation,
        )?,
        None => None,
    };
    let cfg = match (resumed, &session) {
        (Some(cfg), Some(session)) => applied(cfg, session, invocation)?,
        _ => start(&path, &paths, invocation)?,
    };
    let name = invocation.get("name").map(str::to_owned);
    let clock = Clock::from_env();
    let server =
        crate::serve::Serve::new(cfg, &path, &paths.sessions, session.as_deref(), name, clock)?;
    match ingress {
        Ingress::Private(private) => server.run_socket(private)?,
        Ingress::Local(local) => server.run(local)?,
    }
    Ok(0)
}
/// Where `serve` listens: `--bind` and `--port`, loopback without them.
fn bind(invocation: &Invocation<'_>) -> Result<SocketAddr> {
    let host: IpAddr = invocation
        .get("bind")
        .unwrap_or("127.0.0.1")
        .parse()
        .map_err(|_| Error::new("InvalidArgument"))?;
    let standard = match host {
        IpAddr::V4(ip) => ip == std::net::Ipv4Addr::LOCALHOST,
        IpAddr::V6(ip) => ip == std::net::Ipv6Addr::LOCALHOST,
    };
    if !standard {
        return Err(Error::new("UnsafeBind"));
    }
    let port = match invocation.get("port") {
        Some(port) => port.parse().map_err(|_| Error::new("InvalidArgument"))?,
        None => crate::serve::PORT,
    };
    if port == 80 {
        return Err(Error::new("InvalidArgument"));
    }
    Ok(SocketAddr::new(host, port))
}
/// `policy check`: which rule decides `TEXT` for `TOOL`, `shell`, `mcp` or
/// `agent`,
/// with the profile's policy. Exit 0 for allow, 3 for deny, 4 for ask or a
/// program, which only a turn runs.
fn check(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let path = config_path(invocation)?;
    let cfg = missing(
        Config::load(&path, invocation.get("profile")),
        &path,
        invocation,
    )?;
    let [tool, text] = invocation.values[..] else {
        unreachable!("required by grammar")
    };
    let tools = Fact::Detail("tools", "shell, mcp, agent".into());
    let rules = (cfg.file.policy.rules(tool)).ok_or(Error::new("UnknownTool").with(tools))?;
    let decided = rules.decide(text);
    let source = invocation
        .get("config")
        .map_or(path.to_string_lossy(), Into::into);
    let mut report =
        json!({"version":1,"type":"policy","source":source,"profile":cfg.name,"tool":tool});
    let (decision, code) = match Rules::verdict(decided) {
        Verdict::Action(Action::Allow) => (json!("allow"), 0),
        Verdict::Action(Action::Deny) => (json!("deny"), 3),
        Verdict::Action(Action::Ask) => (json!("ask"), 4),
        Verdict::Program(argv) => {
            report["program"] = json!(argv.words());
            (json!("program"), 4)
        }
    };
    report["decision"] = decision;
    if let Some((number, rule)) = decided {
        report["rule"] = json!(number);
        if let Some(regex) = &rule.regex {
            report["regex"] = json!(regex);
        }
    }
    output::json(out, &report)?;
    Ok(code)
}
/// `mcp tools`: each tool of each server a profile offers, or of `SERVER`,
/// and what every profile does with a call to it: hidden, or its policy's
/// decision. A server no profile offers is never started.
fn tools(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let path = config_path(invocation)?;
    let names = missing(Config::names(&path), &path, invocation)?;
    let cfgs = (names.iter())
        .map(|name| Config::load(&path, Some(name)))
        .collect::<Result<Vec<_>>>()?;
    let first = cfgs.first().ok_or(Error::new("MissingProfile"))?;
    let offering = |name: &str| {
        cfgs.iter()
            .find(|cfg| cfg.profile.servers().contains(&name))
    };
    let offered = (first.file.mcp_servers.iter()).filter(|(name, _)| offering(name).is_some());
    let wanted = invocation.values.first();
    if let Some(name) = wanted
        && offering(name).is_none()
    {
        let names = offered.map(|(name, _)| name.to_string());
        let names = Fact::Detail("servers", names.collect::<Vec<_>>().join(", "));
        let server = Fact::Detail("server", (*name).into());
        return Err(Error::new("UnknownServer").with(server).with(names));
    }
    let servers: Vec<_> = offered
        .filter(|(name, _)| wanted.is_none_or(|wanted| **wanted == ***name))
        .collect();
    let _signals = Signals::install()?;
    let clock = Clock::from_env();
    // A server never sees a turn's key, under any name: each key command
    // runs, as a turn's does, so that no profile's key reaches one.
    let mut commands: Vec<(&Config, &str)> = Vec::new();
    for cfg in cfgs.iter().filter(|cfg| {
        let reaches = cfg.profile.servers();
        servers.iter().any(|(name, _)| reaches.contains(&&***name))
    }) {
        if let Some(command) = cfg.profile.api_key_command.as_deref()
            && !commands.iter().any(|(_, known)| *known == command)
        {
            commands.push((cfg, command));
        }
    }
    let keys = (commands.iter())
        .map(|(cfg, command)| turn::api_key(cfg, command, &cancel::CANCELLED, &clock))
        .collect::<Result<Vec<_>>>()?;
    let running = Servers::new(clock.clone());
    for (name, server) in servers {
        let cfg = offering(name).expect("offered");
        let env: Vec<String> = server.env.iter().map(|name| name.to_string()).collect();
        let mut environment = lh_host::executor::scrub(&cfg.variables, &env, None);
        environment.retain(|(_, value)| !keys.iter().any(|key| *value == **key));
        let launch = Launch {
            program: &server.command.program,
            args: &server.command.args,
            environment,
            directory: None,
            logs: None,
        };
        let timeout = Duration::from_secs(cfg.file.command_timeout_s.0.into());
        let until = (clock.now() + timeout, &cancel::CANCELLED);
        let listed = running.tools(name, &launch, true, until);
        let tools = listed.map_err(|failure| {
            let why = match failure {
                McpFailure::Cancelled => return Error::new(Error::CANCELLED),
                McpFailure::Timeout => format!("no list within {}s", timeout.as_secs()),
                McpFailure::Failed(why) => why,
            };
            let server = Fact::Detail("server", name.to_string());
            Error::new("ServerFailed")
                .with(server)
                .with(Fact::Detail("because", why))
        })?;
        for tool in tools {
            let states = cfgs.iter().map(|cfg| {
                let text = format!("{} {}", &**name, tool.name);
                let state = match cfg.profile.shows(name, &tool.name) {
                    false => "hidden".into(),
                    true => match Rules::verdict(cfg.file.policy.mcp.decide(&text)) {
                        Verdict::Program(_) => "program".into(),
                        verdict => verdict.to_string(),
                    },
                };
                format!("{} {state}", cfg.name)
            });
            let states = states.collect::<Vec<_>>().join(", ");
            output::text(out, &format!("{} {} · {states}\n", &**name, tool.name))?;
        }
    }
    out.flush()?;
    Ok(0)
}
/// `init`: the default config; `--force` keeps one that differs as
/// `NAME.old`.
fn init(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let path = config_path(invocation)?;
    match config::init(&path, invocation.has("force"))? {
        true => writeln!(out, "Wrote {}", path.display())?,
        false => writeln!(out, "{} is the default already.", path.display())?,
    }
    let (profile, key) = lh_config::layer::starter();
    match key {
        Some(key) => writeln!(
            out,
            "Next: profile {profile} is the default; it reads its key with: {key}"
        )?,
        None => writeln!(out, "Next: profile {profile} is the default.")?,
    }
    writeln!(
        out,
        "For ChatGPT, run lh auth login and set the chatgpt profile's model."
    )?;
    out.flush()?;
    Ok(0)
}
/// `config show`: the settings that apply, and where each comes from.
fn show(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let path = config_path(invocation)?;
    let shown = Config::show(&path, invocation.get("profile"));
    output::text(out, &missing(shown, &path, invocation)?)?;
    out.flush()?;
    Ok(0)
}

/// `config help`: the manual for the file, from the binary itself, so a
/// reader needs neither the repository nor the source.
fn manual(_invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    out.write_all(lh_config::manual::manual().as_bytes())?;
    out.flush()?;
    Ok(0)
}

/// `config default`: the built-in file, comments included, without writing
/// anything.
fn default_config(_invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    out.write_all(lh_config::layer::DEFAULT.as_bytes())?;
    out.flush()?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_invocation_is_tui_without_changing_headless_grammar() {
        assert_eq!(parse(&[]).unwrap().spec.0, "");
        let args = ["--config", "custom.json", "--session", "./existing"].map(String::from);
        let invocation = parse(&args).unwrap();
        assert_eq!(invocation.spec.0, "");
        assert_eq!(invocation.get("session"), Some("./existing"));
        assert!(parse(&["--json".into()]).is_err());
    }
    #[test]
    fn protected_browser_entry_options_are_paired_and_tcp_stays_local() {
        let args = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
        for line in [
            "serve --socket /private/http.sock",
            "serve --origin https://phone.example",
            "serve --socket /private/http.sock --origin https://phone.example --bind 127.0.0.1",
            "serve --socket /private/http.sock --origin https://phone.example --port 8790",
        ] {
            assert!(parse(&args(line)).is_err(), "{line}");
        }
        assert!(
            parse(&args(
                "serve --socket /private/http.sock --origin https://phone.example"
            ))
            .is_ok()
        );
        for address in [
            "0.0.0.0",
            "::",
            "192.168.1.1",
            "::ffff:192.168.1.1",
            "127.0.0.2",
            "::ffff:127.0.0.1",
        ] {
            let args = args(&format!("serve --bind {address}"));
            assert_eq!(
                bind(&parse(&args).unwrap()).unwrap_err().name(),
                "UnsafeBind"
            );
        }
        for address in ["127.0.0.1", "::1"] {
            let args = args(&format!("serve --bind {address}"));
            assert!(bind(&parse(&args).unwrap()).is_ok());
        }
    }

    #[test]
    fn browser_default_port_normalization_cannot_strip_the_required_authority_port() {
        let args = ["serve", "--port", "80"].map(String::from);
        assert_eq!(
            bind(&parse(&args).unwrap()).unwrap_err().name(),
            "InvalidArgument"
        );
    }

    /// The page is the one `man lh` shows: a name, a synopsis, every command
    /// with the usage it takes, the notes, and the config manual under them.
    /// A page has no table anywhere, and no prose wrapped by the writer.
    #[test]
    fn the_man_page_holds_every_command_and_every_field() {
        let mut out = Vec::new();
        man_page(&mut out).unwrap();
        let page = String::from_utf8(out).unwrap();
        assert!(page.starts_with(".TH LH 1\n"), "{page}");
        for section in [".SH NAME", ".SH SYNOPSIS", ".SH COMMANDS", ".SH NOTES"] {
            assert!(page.contains(&format!("{section}\n")), "{section}");
        }
        for (words, _, what, _) in SPECS {
            let words = match words.is_empty() {
                true => "lh".to_owned(),
                false => format!("lh {words}"),
            };
            let words = roff::text(&words);
            assert!(page.contains(&format!(".B \"{words}\"\n")), "{words}");
            assert!(page.contains(&roff::inline(what)), "{words}: {what}");
        }
        for (usage, what) in FLAGS {
            let usage = roff::text(usage);
            assert!(page.contains(&format!(".B \"{usage}\"\n")), "{usage}");
            assert!(page.contains(&roff::inline(what)), "{usage}: {what}");
        }
        for note in NOTES {
            assert!(page.contains(&roff::inline(note)), "{note}");
        }
        for line in lh_core::command::HELP
            .lines()
            .filter(|line| line.contains("  "))
        {
            let name = roff::text(line.split_once("  ").unwrap().0);
            assert!(page.contains(&format!(".IP \"{name}\" 2\n")), "{line}");
        }
        for field in lh_config::layer::Layer::FIELDS {
            let entry = format!(".IP \"\\fB{}\\fP\" 2\n", field.name);
            assert!(page.contains(&entry), "{}", field.name);
        }
        assert!(!page.contains("| ---"), "a table is not a page");
        assert!(!page.contains("{{fields}}"), "a marker reached the page");
        assert!(page.ends_with('\n'));
    }

    #[test]
    fn the_help_text_is_generated_from_the_commands() {
        let mut out = Vec::new();
        help(&mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        for (words, usage, what, _) in SPECS {
            let lead = row_lead(words, usage);
            assert!(text.contains(&lead), "no command line for {words:?}");
            // What it does is under its own usage, and every word of it is
            // there: the text wraps, and never drops a word.
            let at = text.find(&lead).unwrap();
            let under = &text[at..];
            let said = (under.lines().skip(1))
                .skip_while(|line| line.starts_with(&" ".repeat(lead.len())))
                .take(3)
                .map(|line| line.trim_start())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(said.contains(what), "{words:?} says {said:?}");
            assert!(
                under.lines().nth(1).is_some_and(|line| {
                    line.starts_with(&" ".repeat(lead.len()))
                        || line.starts_with(DESCRIPTION_INDENT)
                }),
                "{words:?}: the usage and what it does are set apart"
            );
            assert!(!what.is_empty() && !what.ends_with('.'), "{what:?}");
        }
        // Every row fits the width the text wraps at.
        for line in text.lines() {
            assert!(line.chars().count() <= HELP_WIDTH, "{line:?}");
        }
        assert!(usage_is_whole(&text, "serve"));
    }

    /// Whether `words`' usage line is all there, in order, wrapped: the
    /// grammar the command parses is the grammar the help prints.
    fn usage_is_whole(text: &str, words: &str) -> bool {
        let spec = SPECS.iter().find(|spec| spec.0 == words).unwrap();
        let flat = (text.split_whitespace()).collect::<Vec<_>>().join(" ");
        let flat = flat.replace(&format!("{words} "), " ");
        flat.contains(&spec.1.split_whitespace().collect::<Vec<_>>().join(" "))
    }

    #[test]
    fn prose_wraps_at_its_spaces_and_a_long_word_keeps_a_row() {
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap("ab abcdefgh", 4), ["ab", "abcdefgh"]);
        assert_eq!(wrap("", 40), [""]);
    }

    #[test]
    fn usage_lines_are_the_grammar() {
        let one = |name, valued| vec![(name, valued)];
        assert_eq!(
            groups(SPECS[1].1),
            [
                (false, one("config", true)),
                (true, one("session", true)),
                (true, vec![("prompt", true), ("prompt-file", true)]),
                (false, one("profile", true)),
                (false, one("model", true)),
                (false, one("effort", true)),
                (false, one("name", true)),
                (false, one("auto", false)),
                (false, one("json", false)),
            ]
        );
        let args = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
        let line = args("run --config x --session ./s --prompt-file - --json");
        let run = parse(&line).unwrap();
        assert!(run.get("prompt-file") == Some("-") && run.has("json"));
        // `--auto` takes no value and belongs to the three turn commands.
        let auto = args("run --config x --session ./s --prompt a --auto");
        assert!(parse(&auto).unwrap().has("auto"));
        assert!(parse(&args("--auto")).unwrap().has("auto"));
        assert!(parse(&args("serve --auto")).unwrap().has("auto"));
        assert!(parse(&args("policy check --auto shell ls")).is_err());
        // `run` names its session like the UI does, with the same grammar.
        let named = args("run --config x --session ./s --prompt a --name parser");
        let named = parse(&named).unwrap();
        assert_eq!(named.get("name"), Some("parser"));
        // A session that is not a path is an id, so it must be one.
        let by_id = args("run --session abc_DEF-123 --prompt a");
        let by_id = parse(&by_id).unwrap();
        assert_eq!(by_id.get("session"), Some("abc_DEF-123"));
        assert!(parse(&args("run --session .. --prompt a")).is_err());
        // A value is never empty, so no option can pass one to clear a name.
        assert!(parse(&args("run --config x --session ./s --prompt a --name")).is_err());
        // Without `--config`, run and the UI use the same default file; the
        // UI also takes a first prompt, but never from stdin, its keyboard.
        assert!(
            parse(&args("run --session ./s --prompt a"))
                .unwrap()
                .get("config")
                .is_none()
        );
        let started = args("--session ./s --prompt-file task.md");
        let started = parse(&started).unwrap();
        assert_eq!(started.get("prompt-file"), Some("task.md"));
        assert!(parse(&args("--session ./s --prompt-file -")).is_err());
        assert!(parse(&args("--prompt a --prompt-file task.md")).is_err());
        // Capitals after no option are values, in order.
        let check = SPECS.iter().find(|spec| spec.0 == "policy check").unwrap();
        assert_eq!(positionals(check.1), [("TOOL", true), ("TEXT", true)]);
        assert!(parse(&args("policy check --profile p mcp files read")).is_err());
        let line = ["policy", "check", "shell", "git status", "--profile", "p"].map(String::from);
        let checked = parse(&line).unwrap();
        assert_eq!(checked.values, ["shell", "git status"]);
        assert_eq!(checked.get("profile"), Some("p"));
        let line = args("mcp tools files");
        let tools = parse(&line).unwrap();
        assert_eq!(tools.values, ["files"]);
        // After `--`, a value may start with `--`, and an option is a value.
        let line = args("policy check -- shell --version");
        assert_eq!(parse(&line).unwrap().values, ["shell", "--version"]);
        let line = args("policy check --profile p -- shell --profile");
        let checked = parse(&line).unwrap();
        assert_eq!(checked.values, ["shell", "--profile"]);
        assert_eq!(checked.get("profile"), Some("p"));
    }
    #[test]
    fn grammar_rejects_ambiguity() {
        let args = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
        for line in [
            "run",
            "run --config x --session ./s --prompt a --prompt-file b",
            "run --config x --session ./s --prompt a --stdin",
            "run --config x --session ./s",
            "run --config x --session ./s --prompt a --effort maximum",
            "auth login --method device",
            "auth login --auth-dir",
            "policy check --policy p --command ls",
            "policy check --config c --command ls",
            "policy check shell",
            "policy check shell ls extra",
            "mcp tools a b",
            "mcp tools --server a",
            "policy check shell -- ls x",
            "policy check -- shell ls --profile p",
            "mcp tools -- a b",
            "init --",
            "init --profile p",
            "init extra",
            "init --force x",
            "config",
            "config show --force",
            "config help --force",
            "config default now",
            "session inspect",
            "auth status --auth-dir x",
            "models --auth-dir x",
            "--effort extreme",
            "--session x --session y",
            "--session-id x",
            "--session .",
            "--session a//b",
            "--session a/",
            "--session a/..",
            "--name",
            "--help --json",
        ] {
            assert!(parse(&args(line)).is_err(), "{line}");
        }
        for (line, expected) in [
            ("--profile p", ""),
            ("auth login --auth-dir x", "auth login"),
            ("auth login --auth-dir x --config c", "auth login"),
            ("auth token --auth-dir x", "auth token"),
            ("auth login", "auth login"),
            ("auth token --config c", "auth token"),
            ("policy check --config c shell ls", "policy check"),
            ("policy check shell ls --profile p", "policy check"),
            ("mcp tools", "mcp tools"),
            ("mcp tools --config c files", "mcp tools"),
            ("init", "init"),
            ("init --config x.json", "init"),
            ("init --force", "init"),
            ("config show", "config show"),
            ("config show --config c --profile p", "config show"),
            ("config help", "config help"),
            ("config default", "config default"),
            ("--effort high", ""),
            ("--session abc_DEF-123", ""),
            ("--session a/b", ""),
            ("--session ~/s", ""),
            (
                "run --config x --session ./s --prompt a --effort default",
                "run",
            ),
        ] {
            assert_eq!(parse(&args(line)).unwrap().spec.0, expected, "{line}");
        }
    }
    /// Both print what the binary holds, so a reader needs no repository.
    #[test]
    fn config_help_and_config_default_print_the_built_in_texts() {
        let args = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
        for (line, expected) in [
            ("config help", lh_config::manual::manual()),
            ("config default", lh_config::layer::DEFAULT.to_owned()),
        ] {
            let words = args(line);
            let invocation = parse(&words).unwrap();
            let mut out = Vec::new();
            assert_eq!((invocation.spec.3)(&invocation, &mut out).unwrap(), 0);
            assert_eq!(String::from_utf8(out).unwrap(), expected, "{line}");
        }
    }
    #[test]
    fn a_session_is_a_directory_only_by_how_it_starts() {
        for dir in ["/s", "./s1", "../s", "~/s", "./a/b", "/tmp/x/child"] {
            assert!(is_path(dir), "{dir}");
        }
        // `PARENT/NAME` is a child's id.
        for id in ["s1", "a/b", "k7m2x9qd/review", ".s", "~s", "..s"] {
            assert!(!is_path(id) && session::id::valid_id(id), "{id}");
        }
    }
}
