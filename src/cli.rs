//! Small explicit grammar; help and validation share the same command table.
use crate::{
    cancel::{self, Signals},
    config::{self, Config, Effort, Paths},
    credentials,
    error::{Error, Result},
    login, output,
    policy::{Action, Policy},
    session,
    turn::{self, Event, Outcome, Sink},
    ui,
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    path::Path,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Command {
    Tui,
    Run,
    Policy,
    Inspect,
    Login,
    AuthAdd,
    Init,
}
/// Each command's words and usage. The usage is also the grammar: every
/// `--name` is an option, required unless inside `[...]` or `(...)`, and takes
/// the value named after it in capitals.
const SPECS: &[(Command, &str, &str)] = &[
    (
        Command::Tui,
        "",
        "[--config FILE] [--session DIR | --session-id ID] [--profile NAME] [--model ID] [--effort VALUE]",
    ),
    (
        Command::Run,
        "run",
        "--config FILE --session DIR (--prompt TEXT | --prompt-file FILE | --stdin) [--profile NAME] [--model ID] [--effort VALUE] [--json]",
    ),
    (
        Command::Policy,
        "policy check",
        "--policy FILE --command TEXT",
    ),
    (Command::Inspect, "session inspect", "DIR"),
    (Command::Login, "auth login", "--auth-dir DIR"),
    (Command::AuthAdd, "auth add", "NAME --endpoint URL"),
    (Command::Init, "init", "[--config FILE]"),
];
/// The options in a usage line: name, required, takes a value.
fn options(usage: &str) -> Vec<(&str, bool, bool)> {
    let (mut depth, mut found) = (0usize, Vec::new());
    let mut tokens = usage.split(' ').peekable();
    while let Some(token) = tokens.next() {
        let word = token.trim_start_matches(['[', '(']);
        depth += token.len() - word.len();
        let bare = word.trim_end_matches([']', ')']);
        let closed = word.len() - bare.len();
        if let Some(name) = bare.strip_prefix("--") {
            let valued = closed == 0
                && tokens.peek().is_some_and(|next| {
                    let next = next.trim_end_matches([']', ')']);
                    !next.is_empty() && next.bytes().all(|b| b.is_ascii_uppercase())
                });
            found.push((name, depth == 0, valued));
        }
        depth -= closed;
    }
    found
}
struct Invocation<'a> {
    command: Command,
    options: BTreeMap<&'a str, &'a str>,
    positional: Option<&'a str>,
}
impl<'a> Invocation<'a> {
    fn get(&self, key: &str) -> Option<&'a str> {
        self.options.get(key).copied()
    }
    fn has(&self, key: &str) -> bool {
        self.options.contains_key(key)
    }
    fn required(&self, key: &str) -> &'a str {
        self.get(key).expect("required by grammar")
    }
}
fn parse(args: &[String]) -> Result<Invocation<'_>> {
    if args.len() > 32 {
        return Err(Error::new("InvalidInvocation"));
    }
    let &(command, words, usage) = SPECS
        .iter()
        .find(|(_, words, _)| {
            !words.is_empty()
                && words.split(' ').eq(args
                    .iter()
                    .take(words.split(' ').count())
                    .map(String::as_str))
        })
        .or_else(|| (args.is_empty() || args[0].starts_with("--")).then_some(&SPECS[0]))
        .ok_or(Error::new("InvalidInvocation"))?;
    let options = options(usage);
    let mut result = Invocation {
        command,
        options: BTreeMap::new(),
        positional: None,
    };
    let mut rest = &args[words.split_whitespace().count()..];
    if command == Command::Inspect {
        if rest.len() != 1 || rest[0].is_empty() {
            return Err(Error::new("InvalidInvocation"));
        }
        result.positional = Some(&rest[0]);
        return Ok(result);
    }
    if command == Command::AuthAdd {
        let name = rest
            .first()
            .filter(|arg| !arg.starts_with("--"))
            .ok_or(Error::new("InvalidInvocation"))?;
        if !credentials::valid_name(name) {
            return Err(Error::new("InvalidInvocation"));
        }
        result.positional = Some(name);
        rest = &rest[1..];
    }
    while let Some(arg) = rest.first() {
        let &(name, _, valued) = arg
            .strip_prefix("--")
            .and_then(|name| options.iter().find(|option| option.0 == name))
            .ok_or(Error::new("InvalidInvocation"))?;
        let value = if valued {
            rest.get(1)
                .filter(|s| !s.is_empty())
                .ok_or(Error::new("InvalidInvocation"))?
                .as_str()
        } else {
            ""
        };
        if result.options.insert(name, value).is_some() {
            return Err(Error::new("InvalidInvocation"));
        }
        rest = &rest[if valued { 2 } else { 1 }..];
    }
    if options
        .iter()
        .any(|&(name, required, _)| required && !result.has(name))
    {
        return Err(Error::new("InvalidInvocation"));
    }
    if command == Command::Run
        && ["prompt", "prompt-file", "stdin"]
            .iter()
            .filter(|k| result.has(k))
            .count()
            != 1
    {
        return Err(Error::new("InvalidInvocation"));
    }
    if result
        .get("model")
        .is_some_and(|model| !config::valid_text(model, 256))
    {
        return Err(Error::new("InvalidInvocation"));
    }
    if result
        .get("effort")
        .is_some_and(|effort| Effort::parse(effort).is_none())
    {
        return Err(Error::new("InvalidInvocation"));
    }
    if result.has("session") && result.has("session-id") {
        return Err(Error::new("InvalidInvocation"));
    }
    if result
        .get("session-id")
        .is_some_and(|id| !session::valid_id(id))
    {
        return Err(Error::new("InvalidInvocation"));
    }
    Ok(result)
}
fn help(out: &mut dyn Write) -> Result<()> {
    writeln!(
        out,
        "harness — bounded inference and policy-controlled shell execution\n"
    )?;
    for (_, words, usage) in SPECS {
        let space = if words.is_empty() { "" } else { " " };
        writeln!(out, "  harness {words}{space}{usage}")?;
    }
    writeln!(
        out,
        "  harness --help\n  harness --version\n\nBare harness opens the terminal UI with a new session; --session DIR or\n--session-id ID resumes one. run sends one message and stops at the first\napproval. init writes a starter config. Policy matches command text; it is not\na sandbox. See README.md."
    )?;
    out.flush()?;
    Ok(())
}
pub fn main() -> u8 {
    (|| {
        let args = (std::env::args_os().skip(1))
            .map(|a| a.into_string().map_err(|_| Error::new("InvalidInvocation")))
            .collect::<Result<Vec<_>>>()?;
        let mut out = output::Stdout::new()?;
        match args.as_slice() {
            [arg] if arg == "--help" => help(&mut out).map(|()| 0),
            [arg] if arg == "--version" => {
                writeln!(out, "harness {}", env!("CARGO_PKG_VERSION"))?;
                Ok(0)
            }
            _ => execute(&parse(&args)?, &mut out),
        }
    })()
    .unwrap_or_else(failure)
}
fn run(invocation: &Invocation<'_>, out: &mut dyn Write, json: bool) -> Result<Outcome> {
    let limit = 256 * 1024;
    // Stdin remains under ordinary signal behavior until we own actual work.
    let bytes = if let Some(prompt) = invocation.get("prompt") {
        prompt.as_bytes().to_vec()
    } else if invocation.has("stdin") {
        let mut bytes = Vec::new();
        std::io::stdin()
            .lock()
            .take((limit + 1) as u64)
            .read_to_end(&mut bytes)?;
        bytes
    } else {
        config::read(Path::new(invocation.required("prompt-file")), limit)?
    };
    if bytes.is_empty() || bytes.len() > limit {
        return Err(Error::new("InvalidPrompt"));
    }
    let prompt = std::str::from_utf8(&bytes).map_err(|_| Error::new("InvalidUtf8"))?;
    let _signals = Signals::install()?;
    let mut cfg = load(Path::new(invocation.required("config")), invocation)?;
    if let Some(effort) = invocation.get("effort").and_then(Effort::parse) {
        cfg.set_effort(effort)?;
    }
    // Text mode: the answer on stdout, anything the caller must act on
    // as JSON lines on stderr.
    let mut emit = |event: &Event| -> Result<()> {
        if json {
            return output::json(out, event);
        }
        match event {
            Event::Text { content } => output::text(out, content),
            Event::Started { .. }
            | Event::ApprovalRequired { .. }
            | Event::Warning { .. }
            | Event::Attempt { error: Some(_), .. } => output::json(&mut std::io::stderr(), event),
            _ => Ok(()),
        }
    };
    let outcome = turn::run(
        &cfg,
        prompt,
        Path::new(invocation.required("session")),
        &mut Sink {
            emit: &mut emit,
            approve: None,
        },
        &cancel::CANCELLED,
    )?;
    if !json {
        writeln!(out)?;
        out.flush()?;
        if outcome == Outcome::ApprovalRequired {
            writeln!(std::io::stderr(), "harness: approval_required")?;
        }
    }
    Ok(outcome)
}
fn load(path: &Path, invocation: &Invocation<'_>) -> Result<Config> {
    Config::load(path, invocation.get("profile"), invocation.get("model")).inspect_err(|error| {
        if error.name() == "InvalidJson"
            && let Some(reason) = config::explain(path)
        {
            let _ = writeln!(std::io::stderr(), "harness: {reason}");
        }
    })
}
fn failure(error: Error) -> u8 {
    let _ = writeln!(std::io::stderr(), "harness: {}", error.name());
    if cancel::check(&cancel::CANCELLED).is_err() {
        return 130;
    }
    match error.name() {
        "InvalidInvocation" => 2,
        "Canceled" => 130,
        _ => 1,
    }
}
fn execute(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    match invocation.command {
        Command::Tui => {
            ui::require_terminal()?;
            let paths = Paths::discover()?;
            let path = invocation
                .get("config")
                .map(Path::new)
                .unwrap_or(&paths.config);
            let path = config::resolve(&std::env::current_dir()?, path)?;
            let cfg = match load(&path, invocation) {
                Err(error)
                    if error.name() == "FileNotFound" && invocation.get("config").is_none() =>
                {
                    output::text(
                        &mut std::io::stderr(),
                        &format!(
                            "No config at {}; create one with: harness init\n",
                            path.display()
                        ),
                    )?;
                    return Err(Error::new("MissingConfiguration"));
                }
                result => result?,
            };
            let session = match (invocation.get("session"), invocation.get("session-id")) {
                (Some(dir), None) => {
                    Some(config::resolve(&std::env::current_dir()?, Path::new(dir))?)
                }
                (None, Some(id)) => {
                    let path = paths.sessions.join(id);
                    if !std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir()) {
                        return Err(Error::new("UnknownSession"));
                    }
                    Some(path)
                }
                _ => None,
            };
            let _signals = Signals::install()?;
            ui::run(
                cfg,
                &path,
                &paths,
                session.as_deref(),
                invocation.get("effort").and_then(Effort::parse),
            )?;
            Ok(0)
        }
        Command::Run => {
            let json = invocation.has("json");
            let result = run(invocation, out, json);
            // Exactly one `done` ends every JSON run, even one that never started.
            if json {
                let (outcome, error) = match &result {
                    Ok(outcome) => (Some(*outcome), None),
                    Err(error) => (None, Some(error.name())),
                };
                output::json(out, &Event::Done { outcome, error })?;
            }
            Ok(match result? {
                Outcome::ApprovalRequired => 4,
                Outcome::Completed => 0,
            })
        }
        Command::Policy => {
            let path = invocation.required("policy");
            let policy = Policy::new(&config::read(Path::new(path), 1024 * 1024)?)?;
            let decision = policy.evaluate(invocation.required("command"))?;
            output::json(
                out,
                &json!({"version":1,"type":"policy","source":path,"decision":decision}),
            )?;
            Ok(match decision.action {
                Action::Allow => 0,
                Action::Deny => 3,
                Action::Ask => 4,
            })
        }
        Command::Inspect => {
            let _signals = Signals::install()?;
            session::inspect(
                Path::new(invocation.positional.unwrap()),
                out,
                &cancel::CANCELLED,
            )?;
            Ok(0)
        }
        Command::Login => {
            let _signals = Signals::install()?;
            login::login(
                Path::new(invocation.required("auth-dir")),
                out,
                &cancel::CANCELLED,
            )?;
            Ok(0)
        }
        Command::AuthAdd => {
            let paths = Paths::discover()?;
            let _signals = Signals::install()?;
            credentials::add(
                out,
                &mut |label| credentials::prompt_secret(label),
                invocation.positional.expect("required by grammar"),
                invocation.required("endpoint"),
                &paths.credentials,
            )?;
            Ok(0)
        }
        Command::Init => {
            let path = match invocation.get("config") {
                Some(path) => config::resolve(&std::env::current_dir()?, Path::new(path))?,
                None => Paths::discover()?.config,
            };
            let policy = config::init(&path)?;
            writeln!(
                out,
                "Wrote {} and {}.\nNext: set the model in the config, then store its key:\n  harness auth add main --endpoint URL",
                path.display(),
                policy.display()
            )?;
            out.flush()?;
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_invocation_is_tui_without_changing_headless_grammar() {
        assert!(parse(&[]).unwrap().command == Command::Tui);
        let args = ["--config", "custom.json", "--session", "existing"].map(String::from);
        let invocation = parse(&args).unwrap();
        assert!(invocation.command == Command::Tui);
        assert_eq!(invocation.get("session"), Some("existing"));
        assert!(parse(&["--json".into()]).is_err());
    }
    #[test]
    fn usage_lines_are_the_grammar() {
        assert_eq!(
            options(SPECS[1].2),
            [
                ("config", true, true),
                ("session", true, true),
                ("prompt", false, true),
                ("prompt-file", false, true),
                ("stdin", false, false),
                ("profile", false, true),
                ("model", false, true),
                ("effort", false, true),
                ("json", false, false),
            ]
        );
        let args = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
        let line = args("run --config x --session s --stdin --json");
        let run = parse(&line).unwrap();
        assert!(run.has("stdin") && run.has("json") && run.get("session") == Some("s"));
    }
    #[test]
    fn grammar_rejects_ambiguity() {
        let args = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
        for line in [
            "run",
            "run --config x --session s --prompt a --stdin",
            "run --config x --session s --prompt a --effort maximum",
            "auth login",
            "auth login --method device",
            "auth add",
            "auth add bad/name --endpoint https://provider.invalid/v1",
            "auth add provider",
            "auth add --endpoint https://provider.invalid/v1",
            "init --profile p",
            "init extra",
            "auth status --auth-dir x",
            "models --auth-dir x",
            "--effort extreme",
            "--session x --session-id y",
            "--session-id a/b",
            "--session-id ..",
            "--help --json",
        ] {
            assert!(parse(&args(line)).is_err(), "{line}");
        }
        for (line, expected) in [
            (
                "auth add provider --endpoint https://provider.invalid/v1",
                Command::AuthAdd,
            ),
            ("--profile p", Command::Tui),
            ("auth login --auth-dir x", Command::Login),
            ("init", Command::Init),
            ("init --config x.json", Command::Init),
            ("--effort high", Command::Tui),
            ("--session-id abc_DEF-123", Command::Tui),
            (
                "run --config x --session s --prompt a --effort off",
                Command::Run,
            ),
        ] {
            assert!(parse(&args(line)).unwrap().command == expected, "{line}");
        }
    }
}
