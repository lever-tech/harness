//! A small explicit grammar: help and validation share one command table.
mod attach;
mod clipboard;
mod daemon;
mod editor;
mod first;
mod grammar;
mod help;
mod mcp;
mod paths;
mod pipe;
mod resolve;
mod run;
mod serve;
mod sessions;
mod setup;
mod spell;
mod stats;
mod tell;
use grammar::*;
use help::*;
use lh_config::roff;
use lh_core::{
    error::{Class, Error, Fact, Result},
    model::Effort,
    policy::{Action, Verdict},
    usage::Billings,
};
use lh_host::{
    auth,
    cancel::{self, Signals},
    clock::Clock,
    config::{Config, Paths},
    executor::Variables,
    file,
    http::Client,
    output,
};
use serde_json::json;
use setup::*;
use std::{
    io::Write,
    path::{Path, PathBuf},
};
pub use tell::take_token;

/// Each command's words, usage, one-line purpose, and handler.
/// The usage is also the grammar: `--name` is an option taking the value named
/// in capitals, `[NAME=]VALUE` or `A|B` one of either kind. A bare option is
/// required, `(a | b)` exactly one of them, `[a | b]` at most one, and `...`
/// after one makes it repeat. Capitals after no option are ordered values,
/// `[A]` optional and `[A]...` many; after `--` all are values. A `TEXT` value
/// is free text: the next word is its value even when it begins with `--`.
/// Usage shared by bare `lh` and `lh attach`.
const ATTACH_USAGE: &str = "[--config FILE] [--state-dir DIR | --host COMMAND] [--session ID] [--profile NAME] [--model NAME] [--auto] [--name NAME] [--effort EFFORT] [--shell [NAME=]VALUE]... [--prompt TEXT | --prompt-file FILE]";

const SPECS: &[Spec] = &[
    (
        "",
        ATTACH_USAGE,
        "open the terminal UI in a new session, or in the one --session names",
        attach::run,
    ),
    (
        "run",
        "[--config FILE] [--state-dir DIR | --host COMMAND] --session ID|new (--prompt TEXT | --prompt-file FILE | --continue) [--profile NAME] [--model NAME] [--auto] [--name NAME] [--effort EFFORT] [--shell [NAME=]VALUE]... [--timeout SECONDS] [--listed] [--json]",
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
        ATTACH_USAGE,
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
        "[--config FILE] [--state-dir DIR] [--listen ADDRESS] [--public-url URL]",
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
        "sessions seen",
        "[--config FILE] [--state-dir DIR | --host COMMAND] [--all | --unseen | --failed | --headless] [SESSION]...",
        "mark what the sessions a filter picks, or the ids named, ended as seen",
        sessions::seen,
    ),
    (
        "sessions",
        "[--config FILE] [--state-dir DIR | --host COMMAND] [--json] [--watch] [--archived]",
        "print the sessions; --watch prints each later change",
        sessions::run,
    ),
    (
        "stats",
        "[--config FILE] [--state-dir DIR] [--since DATE|Nd|Nh] [--until DATE] [--model NAME] [--provider HOST] [--profile NAME] [--purpose reply|summary|warm] [--group-by model|provider|profile|day|week|month] [--active-only] [--json | --jsonl]",
        "analyze token usage, cost, cache hit rate, TTFT, and dec/enc speeds across sessions",
        stats::run,
    ),
    (
        "archive",
        "[--config FILE] [--state-dir DIR | --host COMMAND] [--all | --unseen | --failed | --idle | --headless] [SESSION]...",
        "put a session and its agents away: out of the list, kept on disk",
        sessions::archive,
    ),
    (
        "delete",
        "[--config FILE] [--state-dir DIR | --host COMMAND] [--all | --unseen | --failed | --idle | --headless] [--yes] [SESSION]...",
        "delete a session and its agents: its files are gone",
        sessions::delete,
    ),
    (
        "restore",
        "[--config FILE] [--state-dir DIR | --host COMMAND] ID",
        "bring back a session that was put away",
        sessions::restore,
    ),
    (
        "fork",
        "[--config FILE] [--state-dir DIR | --host COMMAND] [--profile NAME] [--model NAME] [--name NAME] [--effort EFFORT] [--shell [NAME=]VALUE] [--listed] SESSION",
        "copy a session and its agents as a new session, and print its id",
        sessions::fork,
    ),
    (
        "warm",
        "[--config FILE] [--state-dir DIR | --host COMMAND] SESSION",
        "send a session's present prefix to the provider for the least answer it takes, to warm its cache",
        sessions::warm,
    ),
    (
        "paths",
        "[--config FILE] [--state-dir DIR] [--auth-dir DIR] [--json] [NAME]",
        "print where the configuration, state, socket, log and login are",
        paths::run,
    ),
    (
        "policy check",
        "[--config FILE] [--profile NAME] [--json] TOOL TEXT",
        "say which rule decides one call: TOOL is mcp, agent, or a shell's name",
        check,
    ),
    (
        "mcp tools",
        "[--config FILE] [--profile NAME] [--json] [SERVER]",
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
        "[--config FILE] [--auth-dir DIR]",
        "sign in, and keep what the providers need",
        login,
    ),
    (
        "auth token",
        "[--config FILE] [--auth-dir DIR]",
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
        dispatch(&args, &mut out)
    })();
    result.unwrap_or_else(failure)
}
/// Returns the leading arguments before a trailing `--help` or `-h` flag,
/// ignoring `--` and help flags consumed as the free-text value of `--prompt`
/// or positioned after an option-terminating `--`.
fn trailing_help(args: &[String]) -> Option<&[String]> {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            return None;
        }
        if arg == "--prompt" {
            index += 2;
            continue;
        }
        if index + 1 == args.len() {
            return matches!(arg, "--help" | "-h").then_some(&args[..index]);
        }
        if arg.is_empty() || matches!(arg, "--help" | "-h") {
            return None;
        }
        index += 1;
    }
    None
}
fn dispatch(args: &[String], out: &mut dyn Write) -> Result<u8> {
    match args {
        [arg] if matches!(arg.as_str(), "--help" | "-h" | "help") => help(out).map(|()| 0),
        [first, rest @ ..] if first == "help" => {
            let specs = help_exact(rest);
            if specs.is_empty() {
                return Err(invalid(&rest.join(" "), None));
            }
            specs_help(&specs, out).map(|()| 0)
        }
        [arg] if arg == "--man" => man_page(out).map(|()| 0),
        [arg] if arg == "--version" => {
            writeln!(out, "{}", lh_host::NAME_LONG)?;
            Ok(0)
        }
        _ => {
            if let Some(rest) = trailing_help(args) {
                let specs = help_flag(rest);
                if specs.is_empty() {
                    return Err(invalid(&rest.join(" "), None));
                }
                return specs_help(&specs, out).map(|()| 0);
            }
            let invocation = parse(args)?;
            (invocation.spec.3)(&invocation, out)
        }
    }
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
/// Where a session's shells run, as `--shell [NAME=]VALUE` gave them:
/// `VALUE` is the target of the shell `NAME`, or of the profile's first shell
/// when it names none. The owner refuses a name its profile has not.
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
    let (argument, bytes) = match (invocation.get("prompt"), invocation.get("prompt-file")) {
        (Some(prompt), _) => ("--prompt", prompt.as_bytes().to_vec()),
        (_, Some("-")) => (
            "--prompt-file",
            file::read_all(std::io::stdin().lock(), limit)?,
        ),
        (_, Some(path)) => (
            "--prompt-file",
            file::read(Path::new(path), limit)?.into_bytes(),
        ),
        _ => return Ok(None),
    };
    if bytes.len() > limit {
        let wrong = format!("is over its {limit}-byte limit");

        return Err(prompt_invalid(invocation, argument, &wrong));
    }
    let text = String::from_utf8(bytes).map_err(|_| Error::new("InvalidUtf8"))?;
    if text.trim().is_empty() {
        return Err(prompt_invalid(invocation, argument, "is blank"));
    }
    Ok(Some(text))
}
/// A prompt the command line cannot carry: which option, and what is wrong
/// with it, said as a wrong invocation (exit 2) rather than a failure.
fn prompt_invalid(invocation: &Invocation<'_>, argument: &str, wrong: &str) -> Error {
    let reason = format!("{argument} {wrong}");

    invalid(argument, Some(invocation.spec)).with(Fact::Reason(reason))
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
        Config::load(&path, invocation.get("profile"), None),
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
    let code = match decided.verdict() {
        Verdict::Action(Action::Allow) => 0,
        Verdict::Action(Action::Deny) => 3,
        Verdict::Action(Action::Ask) | Verdict::Program(_) => 4,
    };

    if !invocation.has("json") {
        writeln!(out, "{}", decided.describe(tool))?;
        out.flush()?;
        return Ok(code);
    }

    let source = invocation
        .get("config")
        .map_or(path.to_string_lossy(), Into::into);
    let mut report =
        json!({"version":1,"type":"policy","source":source,"profile":cfg.name,"tool":tool});
    let decision = match decided.verdict() {
        Verdict::Action(Action::Allow) => json!("allow"),
        Verdict::Action(Action::Deny) => json!("deny"),
        Verdict::Action(Action::Ask) => json!("ask"),
        Verdict::Program(argv) => {
            report["program"] = json!(argv.words());
            json!("program")
        }
    };
    report["decision"] = decision;
    if let Some(number) = decided.number() {
        report["rule"] = json!(number);
    }
    if let Some(regex) = decided.regex() {
        report["regex"] = json!(regex);
    }
    output::json(out, &report)?;
    Ok(code)
}

fn check_config(path: &Path) -> Result<lh_config::check::Check> {
    Config::check_with(path, |tree| {
        lh_looks::check(tree, |keys| {
            lh_tui::keys::Keymap::with_overrides(keys).map(|_| ())
        })
    })
}

fn config_check(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let path = config_path(invocation)?;
    let checked = missing(check_config(&path), &path, invocation)?;
    output::text(out, &checked.report(std::env::var_os("LH_DEBUG").is_some()))?;
    output::text(out, &keyless(&checked.keys, &auth_dir(invocation)?))?;
    out.flush()?;
    Ok(u8::from(!checked.errors.is_empty()))
}

/// A line for each profile whose key is seen to be missing with nothing run:
/// no error, since a file may name providers a person does not use.
fn keyless(keys: &[(String, String)], login: &Path) -> String {
    let variables = Variables::new(std::env::vars_os().collect());

    keys.iter()
        .filter_map(|(profile, command)| {
            let why = auth::unmet(command, &variables, login)?;
            Some(format!("{profile} cannot answer yet: {why}\n"))
        })
        .collect()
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

/// Let a person repair the source, even when it is not valid YAML yet, then
/// validate the edited file once the editor exits cleanly.
fn config_edit(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let path = config_path(invocation)?;
    editor::edit_file(&path)?;
    validate_edited(&path, out)
}

fn validate_edited(path: &Path, out: &mut dyn Write) -> Result<u8> {
    if !path.try_exists()? {
        return Ok(0);
    }
    let checked = check_config(path)?;
    if checked.errors.is_empty() {
        return Ok(0);
    }
    output::text(out, &checked.report(std::env::var_os("LH_DEBUG").is_some()))?;
    out.flush()?;
    Ok(1)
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
