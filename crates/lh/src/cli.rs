//! A small explicit grammar: help and validation share one command table.
mod attach;
mod daemon;
mod editor;
mod help;
mod mcp;
mod paths;
mod pipe;
mod resolve;
mod run;
mod serve;
mod sessions;
mod setup;
use help::*;
use lh_config::roff;
use lh_core::{
    error::{Class, Error, Fact, Result},
    model::Effort,
    policy::{Action, Rules, Verdict},
};
use lh_host::{
    auth,
    cancel::{self, Signals},
    clock::Clock,
    config::{Config, Paths},
    file,
    http::Client,
    output,
};
use serde_json::json;
use setup::*;
use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
};

type Spec = (&'static str, &'static str, &'static str, Handler);
type Handler = fn(&Invocation<'_>, &mut dyn Write) -> Result<u8>;
/// Each command's words, usage, one-line purpose, and handler.
/// The usage is also the grammar: `--name` is an option taking the value named
/// in capitals, `[NAME=]VALUE` or `A|B` one of either kind. A bare option is
/// required, `(a | b)` exactly one of them, `[a | b]` at most one, and `...`
/// after one makes it repeat. Capitals after no option are ordered values,
/// `[A]` optional; after `--` all are values.
const SPECS: &[Spec] = &[
    (
        "",
        "[--config FILE] [--state-dir DIR | --host COMMAND] [--session ID] [--profile NAME] [--auto] [--name NAME] [--effort EFFORT] [--shell [NAME=]VALUE]... [--prompt TEXT | --prompt-file FILE]",
        "open the terminal UI in a new session, or in the one --session names",
        attach::run,
    ),
    (
        "run",
        "[--config FILE] [--state-dir DIR | --host COMMAND] --session ID|new (--prompt TEXT | --prompt-file FILE | --continue) [--profile NAME] [--auto] [--name NAME] [--effort EFFORT] [--shell [NAME=]VALUE]... [--archive] [--json]",
        "print one reply, stopping at approval; --session new creates a session",
        run::run,
    ),
    (
        "daemon",
        "[--config FILE] [--state-dir DIR] [--build NAME] [--rest SECONDS]",
        "own sessions on a private socket until terminated, or left alone",
        daemon::run,
    ),
    (
        "attach",
        "[--config FILE] [--state-dir DIR | --host COMMAND] [--session ID] [--profile NAME] [--auto] [--name NAME] [--effort EFFORT] [--shell [NAME=]VALUE]... [--prompt TEXT | --prompt-file FILE]",
        "open the terminal on a session the daemon holds, a new one unless --session names it",
        attach::run,
    ),
    (
        "pipe",
        "[--config FILE] [--state-dir DIR]",
        "be the daemon's socket on stdin and stdout, for a client elsewhere: its --host",
        pipe::run,
    ),
    (
        "serve",
        "[--config FILE] [--state-dir DIR] [--listen ADDRESS]",
        "carry the daemon's lines over HTTP, on this machine only: web builds include the browser client",
        serve::run,
    ),
    (
        "next",
        "[--config FILE] [--state-dir DIR | --host COMMAND]",
        "open the first session that needs you",
        attach::next,
    ),
    (
        "sessions",
        "[--state-dir DIR | --host COMMAND] [--config FILE] [--json] [--watch]",
        "print the sessions; --watch prints each later change",
        sessions::run,
    ),
    (
        "archive",
        "[--state-dir DIR | --host COMMAND] [--config FILE] SESSION",
        "put a session and its agents away: out of the list, kept on disk",
        sessions::archive,
    ),
    (
        "delete",
        "[--state-dir DIR | --host COMMAND] [--config FILE] SESSION",
        "delete a session and its agents: its files are gone",
        sessions::delete,
    ),
    (
        "restore",
        "[--state-dir DIR | --host COMMAND] [--config FILE] ID",
        "bring back a session that was put away",
        sessions::restore,
    ),
    (
        "fork",
        "[--state-dir DIR | --host COMMAND] [--config FILE] SESSION",
        "copy a session and its agents as a new session, and print its id",
        sessions::fork,
    ),
    (
        "paths",
        "[--config FILE] [--state-dir DIR]",
        "print where the configuration, the state, the socket and the login are",
        paths::run,
    ),
    (
        "policy check",
        "[--config FILE] [--profile NAME] TOOL TEXT",
        "say which rule decides one call: TOOL is mcp, agent, or a shell's name",
        check,
    ),
    (
        "mcp tools",
        "[--config FILE] [SERVER]",
        "list each MCP tool and its state per profile",
        mcp::tools,
    ),
    (
        "mcp login",
        "[--config FILE] [--profile NAME] NAME",
        "sign in to an offered MCP server through a private terminal",
        mcp::login,
    ),
    (
        "mcp logout",
        "[--config FILE] [--profile NAME] NAME",
        "discard an offered MCP server's stored OAuth tokens",
        mcp::logout,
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
        "config check",
        "[--config FILE]",
        "check every listed profile and the agents it reaches, running nothing",
        config_check,
    ),
    (
        "config show",
        "[--config FILE] [--profile NAME]",
        "print the config that applies",
        show,
    ),
    (
        "config path",
        "[--config FILE]",
        "print the path of the configuration file, even if it does not exist",
        config_location,
    ),
    (
        "config edit",
        "[--config FILE]",
        "open the configuration in your editor without parsing it first",
        config_edit,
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
        "print the built-in config, to start a file from",
        default_config,
    ),
];
/// One group of a usage line: whether it is required, whether its option may
/// be given again, then each option's name and whether it takes a value.
type Group<'a> = (bool, bool, Vec<(&'a str, bool)>);
/// A usage line's groups, in the order written.
fn groups(usage: &str) -> Vec<Group<'_>> {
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
            let valued = !closed && tokens.peek().is_some_and(|next| metavar(next));
            options.push((name, valued));
        }
        inside = (inside || opened) && !closed;
    }
    groups
}
/// Whether an option's next word is the value it takes: capitals, `A|B`, or
/// a value written with its own brackets, as `[NAME=]VALUE`, before any `...`.
fn metavar(next: &str) -> bool {
    let next = next.strip_suffix("...").unwrap_or(next);
    let next = next.trim_end_matches([']', ')']);
    // Bracketed, and not another option: what stands in the brackets is a
    // value's own form.
    if let Some(inner) = next.strip_prefix('[') {
        return !inner.starts_with("--");
    }
    next == "ID|new"
        || (!next.is_empty() && next.bytes().all(|b| b.is_ascii_uppercase() || b == b'|'))
}
/// A usage line's values that follow no option, and whether each is required.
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
    spec: &'static Spec,
    /// Each option's values, in the order written: one, unless the grammar
    /// lets it repeat.
    options: BTreeMap<&'a str, Vec<&'a str>>,
    values: Vec<&'a str>,
}
impl<'a> Invocation<'a> {
    fn get(&self, key: &str) -> Option<&'a str> {
        self.all(key).first().copied()
    }
    /// Every value of `key`, in the order written, for one that repeats.
    fn all(&self, key: &str) -> &[&'a str] {
        self.options.get(key).map_or(&[], Vec::as_slice)
    }
    fn has(&self, key: &str) -> bool {
        self.options.contains_key(key)
    }
    /// Reject the exact option/group that failed, with its command's usage.
    fn validate(&self, groups: &[Group]) -> Result<()> {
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
        }
        if let Some(id) = self.get("session")
            && (!lh_host::session::id::valid_id(id) || id.starts_with("~/"))
        {
            return Err(invalid(&format!("--session {id}"), Some(self.spec)));
        }
        Ok(())
    }
}
fn invalid(argument: &str, spec: Option<&Spec>) -> Error {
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

/// No command begins as `args` do. Where their first word begins some, the
/// usage names what may follow it.
fn unknown(args: &[String]) -> Error {
    let first = args.first().map_or("", String::as_str);
    let follows = |(words, ..): &Spec| words.strip_prefix(first)?.strip_prefix(' ');
    let family: Vec<&str> = SPECS.iter().filter_map(follows).collect();

    if first.is_empty() || family.is_empty() {
        return invalid(first, None);
    }

    let said: Vec<&str> = args.iter().take(2).map(String::as_str).collect();

    Error::new(Error::INVALID_INVOCATION)
        .with(Fact::Detail("argument", said.join(" ")))
        .with(Fact::Detail(
            "usage",
            format!("lh {first} {}", family.join(" | ")),
        ))
}

/// A command met after options, where the options alone open the UI: it
/// is told that it comes first, with what may follow it.
fn late(arg: &str) -> Option<Error> {
    let begins = |(words, ..): &&Spec| !arg.is_empty() && words.split(' ').next() == Some(arg);
    let family: Vec<&Spec> = SPECS.iter().filter(begins).collect();

    let usage = match family[..] {
        [] => return None,
        [(words, usage, ..)] => written(words, usage),
        _ => {
            let follows = |(words, ..): &&Spec| words.strip_prefix(arg)?.strip_prefix(' ');
            let follow: Vec<&str> = family.iter().filter_map(follows).collect();

            format!("lh {arg} {}", follow.join(" | "))
        }
    };
    let error = Error::new(Error::INVALID_INVOCATION)
        .with(Fact::Detail("argument", arg.into()))
        .with(Fact::Reason("a command comes before its options".into()))
        .with(Fact::Detail("usage", usage));

    Some(error)
}

/// The command whose words start `args`. Bare options open the UI.
fn spec(args: &[String]) -> Option<&'static Spec> {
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
            if invocation.values.len() == positionals.len() {
                let late = spec.0.is_empty().then(|| late(arg)).flatten();

                return Err(late.unwrap_or_else(|| invalid(arg, Some(spec))));
            }
            invocation.values.push(arg);
            rest = tail;
            continue;
        }
        let &(name, valued) = (arg.strip_prefix("--"))
            .and_then(|name| options.clone().find(|option| option.0 == name))
            .ok_or_else(|| invalid(arg, Some(spec)))?;
        let (value, tail) = match (valued, tail.split_first()) {
            (false, _) => ("", tail),
            (true, Some((value, tail))) if !value.is_empty() && !value.starts_with("--") => {
                (value.as_str(), tail)
            }
            (true, _) => return Err(invalid(arg, Some(spec))),
        };
        let values = invocation.options.entry(name).or_default();
        if !values.is_empty() && !repeated.contains(&name) {
            return Err(invalid(arg, Some(spec)));
        }
        values.push(value);
        rest = tail;
    }
    let required = positionals.iter().filter(|(_, required)| *required).count();
    invocation.validate(&groups)?;
    if invocation.values.len() < required {
        return Err(invalid(positionals[invocation.values.len()].0, Some(spec)));
    }
    Ok(invocation)
}
pub fn main() -> u8 {
    let result = (|| {
        let raw: Vec<_> = std::env::args_os().skip(1).collect();
        let args = raw
            .into_iter()
            .map(|a| {
                a.into_string()
                    .map_err(|_| Error::new(Error::INVALID_INVOCATION))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut out = output::Stdout::new()?;
        match args.as_slice() {
            [arg] if matches!(arg.as_str(), "--help" | "-h" | "help") => help(&mut out).map(|()| 0),
            [first, rest @ ..] if first == "help" => {
                let spec = help_spec(rest).ok_or_else(|| invalid(&rest.join(" "), None))?;
                command_help(spec, &mut out).map(|()| 0)
            }
            [rest @ .., last] if matches!(last.as_str(), "--help" | "-h") => {
                let spec = help_spec(rest).ok_or_else(|| invalid(&rest.join(" "), None))?;
                command_help(spec, &mut out).map(|()| 0)
            }
            [arg] if arg == "--man" => man_page(&mut out).map(|()| 0),
            [arg] if arg == "--version" => {
                writeln!(out, "{}", lh_host::NAME)?;
                Ok(0)
            }
            _ => {
                let invocation = parse(&args)?;
                (invocation.spec.3)(&invocation, &mut out)
            }
        }
    })();
    result.unwrap_or_else(failure)
}
/// The effort `--effort` names, if it is given: one of `Effort::ALL`, by
/// the word a config calls it.
fn effort(invocation: &Invocation<'_>) -> Result<Option<Effort>> {
    let Some(text) = invocation.get("effort") else {
        return Ok(None);
    };
    let named = Effort::ALL
        .into_iter()
        .find(|effort| effort.label() == text);

    match named {
        Some(effort) => Ok(Some(effort)),
        None => Err(invalid(&format!("--effort {text}"), Some(invocation.spec))),
    }
}
/// Where each of a new session's shells runs, as `--shell [NAME=]VALUE` gave
/// it: `VALUE` is the target of the shell `NAME`, or of the profile's first
/// shell when it names none. The owner refuses a name its profile has not.
fn shells(invocation: &Invocation<'_>) -> Result<Vec<(Option<String>, String)>> {
    let mut shells = Vec::new();
    for raw in invocation.all("shell") {
        // A left side that is no shell's name leaves the whole value a
        // target: a directory with an `=` in it is not one.
        let (name, target) = match raw.split_once('=') {
            Some((name, target)) if lh_core::conversation::shell_named(name) => {
                (Some(name), target)
            }
            _ => (None, *raw),
        };
        if target.is_empty() {
            return Err(invalid(&format!("--shell {raw}"), Some(invocation.spec)));
        }
        shells.push((name.map(str::to_owned), target.to_owned()));
    }
    Ok(shells)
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
/// A client with the proxy and CA of `--config`, else of the default config.
/// A login may come before a config or with no home directory: then there
/// is no default config, and the client has neither.
fn client(invocation: &Invocation<'_>) -> Result<Client> {
    let file = match invocation.get("config") {
        Some(path) => Some(Config::authentication(Path::new(path))?),
        None => match Paths::discover() {
            Ok(paths) if paths.config.try_exists()? => Some(Config::authentication(&paths.config)?),
            _ => None,
        },
    };
    let (ca, proxy_env) = file.unwrap_or((None, false));
    Client::new(ca.as_deref(), proxy_env, Clock::from_env())
}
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
            failure(error);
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
/// `policy check`: which rule decides `TEXT` for `TOOL` (`mcp`, `agent`, a
/// shell of the profile, or another tool its policy names), with the
/// profile's policy. Exit 0 for allow, 3 for deny, 4 for ask
/// or a program, which only a turn runs.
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
    let policy = &cfg.profile.policy;
    let shells = cfg.profile.shells.iter().map(|shell| shell.name.as_str());
    let mut tools: Vec<&str> = shells.chain(["mcp", "agent"]).collect();
    tools.extend(
        policy
            .tools()
            .filter(|name| !tools.contains(name))
            .collect::<Vec<_>>(),
    );

    if !tools.contains(&tool) {
        let tools = Fact::Detail("tools", tools.join(", "));
        return Err(Error::new("UnknownTool").with(tools));
    }
    let decided = policy.rules(tool).decide(text);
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
fn config_check(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let path = config_path(invocation)?;
    let checked = missing(Config::check(&path), &path, invocation)?;
    output::text(out, &checked.report(std::env::var_os("LH_DEBUG").is_some()))?;
    out.flush()?;
    Ok(u8::from(!checked.errors.is_empty()))
}

/// `config show`: the settings that apply, and where each comes from.
fn show(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let path = config_path(invocation)?;
    let shown = Config::show(&path, invocation.get("profile"));
    output::text(out, &missing(shown, &path, invocation)?)?;
    out.flush()?;
    Ok(0)
}

/// A path to open or pass to another command, not a display abbreviation.
fn config_location(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let path = config_path(invocation)?;
    out.write_all(path.as_os_str().as_encoded_bytes())?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(0)
}

/// Let a person repair the source, even when it is not valid YAML yet.
fn config_edit(invocation: &Invocation<'_>, _out: &mut dyn Write) -> Result<u8> {
    let path = config_path(invocation)?;
    editor::edit_file(&path)?;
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
mod tests;
