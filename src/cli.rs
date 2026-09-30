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
struct Spec {
    command: Command,
    words: &'static [&'static str],
    options: &'static [&'static str],
    required: &'static [&'static str],
    usage: &'static str,
}
const SPECS: &[Spec] = &[
    Spec {
        command: Command::Tui,
        words: &[],
        options: &[
            "config",
            "session",
            "session-id",
            "model",
            "profile",
            "effort",
        ],
        required: &[],
        usage: "[--config FILE] [--session DIR | --session-id ID] [--profile NAME] [--model ID] [--effort VALUE]",
    },
    Spec {
        command: Command::Run,
        words: &["run"],
        options: &[
            "config",
            "session",
            "prompt",
            "prompt-file",
            "stdin",
            "model",
            "profile",
            "effort",
            "json",
        ],
        required: &["config", "session"],
        usage: "--config FILE --session DIR (--prompt TEXT | --prompt-file FILE | --stdin) [--profile NAME] [--model ID] [--effort VALUE] [--json]",
    },
    Spec {
        command: Command::Policy,
        words: &["policy", "check"],
        options: &["policy", "command"],
        required: &["policy", "command"],
        usage: "--policy FILE --command TEXT",
    },
    Spec {
        command: Command::Inspect,
        words: &["session", "inspect"],
        options: &[],
        required: &[],
        usage: "DIR",
    },
    Spec {
        command: Command::Login,
        words: &["auth", "login"],
        options: &["auth-dir"],
        required: &["auth-dir"],
        usage: "--auth-dir DIR",
    },
    Spec {
        command: Command::AuthAdd,
        words: &["auth", "add"],
        options: &["endpoint"],
        required: &["endpoint"],
        usage: "NAME --endpoint URL",
    },
    Spec {
        command: Command::Init,
        words: &["init"],
        options: &["config"],
        required: &[],
        usage: "[--config FILE]",
    },
];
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
    let spec = SPECS
        .iter()
        .find(|s| {
            !s.words.is_empty()
                && args.len() >= s.words.len()
                && args.iter().zip(s.words).all(|(a, b)| a == b)
        })
        .or_else(|| (args.is_empty() || args[0].starts_with("--")).then_some(&SPECS[0]))
        .ok_or(Error::new("InvalidInvocation"))?;
    let mut result = Invocation {
        command: spec.command,
        options: BTreeMap::new(),
        positional: None,
    };
    let mut rest = &args[spec.words.len()..];
    if spec.command == Command::Inspect {
        if rest.len() != 1 || rest[0].is_empty() {
            return Err(Error::new("InvalidInvocation"));
        }
        result.positional = Some(&rest[0]);
        return Ok(result);
    }
    if spec.command == Command::AuthAdd {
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
        let name = arg
            .strip_prefix("--")
            .filter(|name| spec.options.contains(name))
            .ok_or(Error::new("InvalidInvocation"))?;
        let boolean = matches!(name, "json" | "stdin");
        let value = if boolean {
            ""
        } else {
            rest.get(1)
                .filter(|s| !s.is_empty())
                .ok_or(Error::new("InvalidInvocation"))?
                .as_str()
        };
        if result.options.insert(name, value).is_some() {
            return Err(Error::new("InvalidInvocation"));
        }
        rest = &rest[if boolean { 1 } else { 2 }..];
    }
    if spec.required.iter().any(|key| !result.has(key)) {
        return Err(Error::new("InvalidInvocation"));
    }
    if spec.command == Command::Run
        && ["prompt", "prompt-file", "stdin"]
            .iter()
            .filter(|k| result.has(k))
            .count()
            != 1
    {
        return Err(Error::new("InvalidInvocation"));
    }
    if spec.command == Command::AuthAdd && result.positional.is_none() {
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
    for spec in SPECS {
        let words = spec.words.join(" ");
        writeln!(
            out,
            "  harness {}{}{}",
            words,
            if words.is_empty() { "" } else { " " },
            spec.usage
        )?;
    }
    writeln!(
        out,
        "  harness --help\n  harness --version\n\nBare harness opens the terminal UI with a new session; --session DIR or\n--session-id ID resumes one. run sends one message and stops at the first\napproval. init writes a starter config. Policy matches command text; it is not\na sandbox. See README.md."
    )?;
    out.flush()?;
    Ok(())
}
pub fn main() -> u8 {
    let args = match std::env::args_os()
        .skip(1)
        .map(|a| a.into_string().map_err(|_| Error::new("InvalidInvocation")))
        .collect::<Result<Vec<_>>>()
    {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    let mut out = match output::Stdout::new() {
        Ok(out) => out,
        Err(error) => return failure(error),
    };
    let standalone = match args.as_slice() {
        [arg] if arg == "--help" => Some(help(&mut out)),
        [arg] if arg == "--version" => {
            Some(writeln!(out, "harness {}", env!("CARGO_PKG_VERSION")).map_err(Error::from))
        }
        _ => None,
    };
    if let Some(result) = standalone {
        return match result {
            Ok(()) => 0,
            Err(error) => failure(error),
        };
    }
    let invocation = match parse(&args) {
        Ok(invocation) => invocation,
        Err(error) => return failure(error),
    };
    match execute(&invocation, &mut out) {
        Ok(code) => code,
        Err(error) => failure(error),
    }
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
                (None, None) => None,
                (Some(_), Some(_)) => return Err(Error::new("InvalidInvocation")),
            };
            let _signals = Signals::install()?;
            ui::run(
                cfg,
                &path,
                &paths.sessions,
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
    const ENDPOINT: &str = "https://provider.invalid/v1/chat/completions";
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
    fn grammar_rejects_ambiguity() {
        for words in [
            vec!["run"],
            vec![
                "run",
                "--config",
                "x",
                "--session",
                "s",
                "--prompt",
                "a",
                "--stdin",
            ],
            vec!["auth", "login"],
            vec!["auth", "login", "--method", "device"],
            vec!["auth", "add"],
            vec!["auth", "add", "bad name", "--endpoint", ENDPOINT],
            vec!["auth", "add", "provider"],
            vec!["auth", "add", "--endpoint", ENDPOINT],
            vec!["init", "--profile", "p"],
            vec!["init", "extra"],
            vec!["auth", "status", "--auth-dir", "x"],
            vec!["models", "--auth-dir", "x"],
            vec!["--effort", "extreme"],
            vec!["--session", "x", "--session-id", "y"],
            vec!["--session-id", "a/b"],
            vec!["--session-id", ".."],
            vec![
                "run",
                "--config",
                "x",
                "--session",
                "s",
                "--prompt",
                "a",
                "--effort",
                "maximum",
            ],
            vec!["--help", "--json"],
        ] {
            assert!(parse(&words.into_iter().map(String::from).collect::<Vec<_>>()).is_err());
        }
        for (words, expected) in [
            (
                vec!["auth", "add", "provider", "--endpoint", ENDPOINT],
                Command::AuthAdd,
            ),
            (vec!["--profile", "p"], Command::Tui),
            (vec!["auth", "login", "--auth-dir", "x"], Command::Login),
            (vec!["init"], Command::Init),
            (vec!["init", "--config", "x.json"], Command::Init),
            (vec!["--effort", "high"], Command::Tui),
            (vec!["--session-id", "abc_DEF-123"], Command::Tui),
            (
                vec![
                    "run",
                    "--config",
                    "x",
                    "--session",
                    "s",
                    "--prompt",
                    "a",
                    "--effort",
                    "off",
                ],
                Command::Run,
            ),
        ] {
            let args = words.into_iter().map(String::from).collect::<Vec<_>>();
            assert!(parse(&args).unwrap().command == expected);
        }
    }
}
