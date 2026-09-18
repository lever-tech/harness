//! Small explicit grammar; help and validation share the same command table.
use crate::{
    app::{self, Presentation},
    auth,
    cancel::{self, Signals},
    config::{self, Config},
    error::{Error, Result},
    login::{self, Method},
    models, output,
    policy::{Action, Policy},
    session, setup, tui, tui_config,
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
    Infer,
    Policy,
    Inspect,
    Login,
    Setup,
    Status,
    Models,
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
        options: &["config", "session", "model"],
        required: &[],
        usage: "[--config FILE] [--session DIR] [--model ID]",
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
            "json",
        ],
        required: &["config", "session"],
        usage: "--config FILE --session DIR (--prompt TEXT | --prompt-file FILE | --stdin) [--model ID] [--json]",
    },
    Spec {
        command: Command::Infer,
        words: &["infer"],
        options: &["config", "request", "model", "json"],
        required: &["config", "request"],
        usage: "--config FILE --request FILE [--model ID] [--json]",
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
        options: &["auth-dir", "method"],
        required: &[],
        usage: "[--auth-dir DIR [--method browser|device]]",
    },
    Spec {
        command: Command::Setup,
        words: &["auth", "setup"],
        options: &["auth-dir"],
        required: &["auth-dir"],
        usage: "--auth-dir DIR",
    },
    Spec {
        command: Command::Status,
        words: &["auth", "status"],
        options: &["auth-dir"],
        required: &["auth-dir"],
        usage: "--auth-dir DIR",
    },
    Spec {
        command: Command::Models,
        words: &["models"],
        options: &["auth-dir", "json"],
        required: &["auth-dir"],
        usage: "--auth-dir DIR [--json]",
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
    if spec.command == Command::Login && result.has("method") && !result.has("auth-dir") {
        return Err(Error::new("InvalidInvocation"));
    }
    if result
        .get("model")
        .is_some_and(|model| !config::valid_text(model, 256))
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
        "  harness --help\n  harness --version\n\nBare harness opens the TUI using XDG configuration and a new private session.\nrun submits one new message: create DIR if absent, otherwise continue its closed conversation.\nThe TUI offers approve-once/deny for ask rules; headless run stops with approval_required.\nNo retries, provider fallback, or implicit credentials.\nPolicy is command-text matching, not a sandbox. See README.md."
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
        Err(error) => return failure(error, false),
    };
    let mut out = match output::Stdout::new() {
        Ok(out) => out,
        Err(error) => return failure(error, false),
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
            Err(error) => failure(error, false),
        };
    }
    let invocation = match parse(&args) {
        Ok(invocation) => invocation,
        Err(error) => return failure(error, false),
    };
    let machine = invocation.has("json");
    match execute(&invocation, &mut out) {
        Ok(code) => code,
        Err(error) => {
            if machine {
                let _ = output::json(
                    &mut out,
                    &json!({"version":1,"type":"final","outcome":"failed","error_name":error.name()}),
                );
            }
            failure(error, machine)
        }
    }
}
fn failure(error: Error, _machine: bool) -> u8 {
    let _ = writeln!(std::io::stderr(), "harness: {}", error.name());
    if cancel::check(&cancel::CANCELLED).is_err() {
        return 130;
    }
    match error.name() {
        "InvalidInvocation" | "InvalidLoginMethod" => 2,
        "Canceled" => 130,
        _ => 1,
    }
}
fn execute(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    match invocation.command {
        Command::Tui => {
            tui::require_terminal()?;
            let paths = tui_config::Paths::discover()?;
            let path = invocation
                .get("config")
                .map(Path::new)
                .unwrap_or(&paths.config);
            let cfg = match Config::load(path, invocation.get("model")) {
                Err(error)
                    if error.name() == "FileNotFound" && invocation.get("config").is_none() =>
                {
                    output::text(
                        &mut std::io::stderr(),
                        &format!(
                            "Create {} with your endpoint, model, and policy; see examples/config.json.\nFor ChatGPT guided setup, run: harness auth login\n",
                            path.display()
                        ),
                    )?;
                    return Err(Error::new("MissingConfiguration"));
                }
                result => result?,
            };
            let settings = tui_config::Settings::load(&paths.ui)?;
            let _signals = Signals::install()?;
            tui::run(
                cfg,
                settings,
                &paths.sessions,
                invocation.get("session").map(Path::new),
            )?;
            Ok(0)
        }
        Command::Run | Command::Infer => {
            let limit = if invocation.command == Command::Run {
                256 * 1024
            } else {
                1024 * 1024
            };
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
                config::read(
                    Path::new(
                        invocation
                            .get("prompt-file")
                            .or(invocation.get("request"))
                            .unwrap(),
                    ),
                    limit,
                )?
            };
            if bytes.is_empty() || bytes.len() > limit {
                return Err(Error::new("InvalidPrompt"));
            }
            let prompt = std::str::from_utf8(&bytes).map_err(|_| Error::new("InvalidUtf8"))?;
            let _signals = Signals::install()?;
            let cfg = Config::load(
                Path::new(invocation.required("config")),
                invocation.get("model"),
            )?;
            let mut presentation = if invocation.has("json") {
                Presentation::Json(out)
            } else {
                Presentation::Text(out)
            };
            let outcome = if invocation.command == Command::Run {
                app::run(
                    &cfg,
                    prompt,
                    Path::new(invocation.required("session")),
                    &mut presentation,
                    &cancel::CANCELLED,
                )?
            } else {
                app::infer(&cfg, &bytes, &mut presentation, &cancel::CANCELLED)?
            };
            if presentation.machine() {
                presentation.emit(&json!({"version":1,"type":"final","outcome":outcome}))?;
            } else {
                writeln!(out)?;
                out.flush()?;
                if outcome != "completed" {
                    writeln!(std::io::stderr(), "harness: {outcome}")?;
                }
            }
            Ok(match outcome {
                "approval_required" => 4,
                "step_limit" => 5,
                _ => 0,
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
            if let Some(path) = invocation.get("auth-dir") {
                let method = Method::parse(invocation.get("method").unwrap_or("device"))?;
                let _signals = Signals::install()?;
                login::login(Path::new(path), out, &cancel::CANCELLED, method)?;
            } else {
                setup::guided(&mut std::io::stdin().lock(), out, None)?;
            }
            Ok(0)
        }
        Command::Setup => {
            setup::guided(
                &mut std::io::stdin().lock(),
                out,
                Some(Path::new(invocation.required("auth-dir"))),
            )?;
            Ok(0)
        }
        Command::Status => {
            let _signals = Signals::install()?;
            auth::status(
                Path::new(invocation.required("auth-dir")),
                out,
                &cancel::CANCELLED,
            )?;
            Ok(0)
        }
        Command::Models => {
            let _signals = Signals::install()?;
            models::list(
                Path::new(invocation.required("auth-dir")),
                &cancel::CANCELLED,
            )?
            .write(out, invocation.has("json"))?;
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
            vec![
                "infer",
                "--config",
                "x",
                "--request",
                "r",
                "--json",
                "--json",
            ],
            vec!["auth", "login", "--method", "device"],
            vec!["--help", "--json"],
        ] {
            assert!(parse(&words.into_iter().map(String::from).collect::<Vec<_>>()).is_err());
        }
    }
}
