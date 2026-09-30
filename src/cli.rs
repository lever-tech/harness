//! Small explicit grammar; help and validation share the same command table.
use crate::{
    app::{self, Presentation},
    auth,
    cancel::{self, Signals},
    config::{self, Config, Effort},
    credentials,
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
    AuthAdd,
    ConfigInit,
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
        command: Command::Infer,
        words: &["infer"],
        options: &["config", "request", "model", "profile", "effort", "json"],
        required: &["config", "request"],
        usage: "--config FILE --request FILE [--profile NAME] [--model ID] [--effort VALUE] [--json]",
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
        command: Command::AuthAdd,
        words: &["auth", "add"],
        options: &["endpoint"],
        required: &["endpoint"],
        usage: "NAME --endpoint URL",
    },
    Spec {
        command: Command::ConfigInit,
        words: &["config", "init"],
        options: &[
            "auth-dir",
            "endpoint",
            "model",
            "credential",
            "extra-body",
            "profile",
            "default",
        ],
        required: &["profile"],
        usage: "--profile NAME (--auth-dir DIR | (--endpoint URL | --credential NAME) --model ID) [--extra-body JSON] [--default]",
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
        let boolean = matches!(name, "json" | "stdin" | "default");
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
    if spec.command == Command::AuthAdd && result.positional.is_none() {
        return Err(Error::new("InvalidInvocation"));
    }
    if spec.command == Command::ConfigInit {
        let chatgpt = result.has("auth-dir");
        let named = result.has("credential");
        let explicit = result.has("endpoint");
        if chatgpt {
            if named || explicit || result.has("model") || result.has("extra-body") {
                return Err(Error::new("InvalidInvocation"));
            }
        } else if !result.has("model") || named == explicit {
            return Err(Error::new("InvalidInvocation"));
        }
        if result
            .get("credential")
            .is_some_and(|name| !credentials::valid_name(name))
        {
            return Err(Error::new("InvalidInvocation"));
        }
        if result
            .get("profile")
            .is_some_and(|name| !credentials::valid_name(name))
        {
            return Err(Error::new("InvalidInvocation"));
        }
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
        "  harness --help\n  harness --version\n\nBare harness opens the TUI using XDG configuration and a new private session;\n--session DIR or --session-id ID resumes an existing one.\nrun submits one new message: create DIR if absent, otherwise continue its closed conversation.\nThe TUI offers approve-once/deny for ask rules; headless run stops with approval_required.\nNo retries, provider fallback, or implicit credentials.\nPolicy is command-text matching, not a sandbox. See README.md."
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
            let path = config::resolve(&std::env::current_dir()?, path)?;
            let cfg = match Config::load(&path, invocation.get("profile"), invocation.get("model"))
            {
                Err(error)
                    if error.name() == "FileNotFound" && invocation.get("config").is_none() =>
                {
                    output::text(
                        &mut std::io::stderr(),
                        &format!(
                            "Create {} with profiles; see examples/config.json.\nSetup: harness auth add NAME --endpoint URL; harness config init --profile NAME --credential NAME --model ID; ChatGPT: harness auth login then harness config init --profile NAME --auth-dir DIR\n",
                            path.display()
                        ),
                    )?;
                    return Err(Error::new("MissingConfiguration"));
                }
                result => result?,
            };
            let settings = tui_config::Settings::load(&paths.ui)?;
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
            tui::run(
                cfg,
                &path,
                settings,
                &paths.sessions,
                session.as_deref(),
                invocation.get("effort").and_then(Effort::parse),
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
            let mut cfg = Config::load(
                Path::new(invocation.required("config")),
                invocation.get("profile"),
                invocation.get("model"),
            )?;
            if let Some(effort) = invocation.get("effort").and_then(Effort::parse) {
                cfg.set_effort(effort)?;
            }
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
            let _signals = Signals::install()?;
            if let Some(path) = invocation.get("auth-dir") {
                let method = Method::parse(invocation.get("method").unwrap_or("device"))?;
                login::login(Path::new(path), out, &cancel::CANCELLED, method)?;
            } else {
                setup::login_prompted(&mut std::io::stdin().lock(), out)?;
            }
            Ok(0)
        }
        Command::AuthAdd => {
            let paths = tui_config::Paths::discover()?;
            let _signals = Signals::install()?;
            setup::add_credential(
                out,
                &mut |label| credentials::prompt_secret(label),
                invocation
                    .positional
                    .ok_or(Error::new("InvalidInvocation"))?,
                invocation.required("endpoint"),
                &paths,
            )?;
            Ok(0)
        }
        Command::ConfigInit => {
            let paths = tui_config::Paths::discover()?;
            let extra_body = match invocation.get("extra-body") {
                Some(text) => {
                    let value = crate::json::value(text.as_bytes())
                        .map_err(|_| Error::new("InvalidInvocation"))?;
                    Some(
                        value
                            .as_object()
                            .cloned()
                            .ok_or(Error::new("InvalidInvocation"))?,
                    )
                }
                None => None,
            };
            let source = if let Some(dir) = invocation.get("auth-dir") {
                setup::Source::ChatGpt(Path::new(dir))
            } else if let Some(name) = invocation.get("credential") {
                setup::Source::Credential {
                    name,
                    model: invocation.required("model"),
                }
            } else {
                setup::Source::Endpoint {
                    endpoint: invocation.required("endpoint"),
                    model: invocation.required("model"),
                }
            };
            setup::guided_config(
                &mut std::io::stdin().lock(),
                out,
                setup::ProfileSpec {
                    name: invocation.required("profile"),
                    extra_body: extra_body.as_ref(),
                    default: invocation.has("default"),
                },
                source,
                &paths,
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
            vec!["auth", "add"],
            vec!["auth", "add", "bad name", "--endpoint", ENDPOINT],
            vec!["auth", "add", "provider"],
            vec!["auth", "add", "--endpoint", ENDPOINT],
            vec!["config", "init"],
            vec!["config", "init", "--endpoint", ENDPOINT],
            vec!["config", "init", "--model", "m"],
            vec!["config", "init", "--credential", "provider"],
            vec!["config", "init", "--auth-dir", "x", "--extra-body", "{}"],
            vec![
                "config",
                "init",
                "--auth-dir",
                "x",
                "--endpoint",
                ENDPOINT,
                "--model",
                "m",
            ],
            vec!["config", "init", "--auth-dir", "x", "--model", "m"],
            vec![
                "config",
                "init",
                "--endpoint",
                ENDPOINT,
                "--credential",
                "provider",
                "--model",
                "m",
            ],
            vec![
                "config",
                "init",
                "--credential",
                "provider",
                "--model",
                "m",
                "--credential",
                "other",
            ],
            vec!["config", "init", "--credential", "bad name", "--model", "m"],
            vec!["config", "init", "--profile", "bad name", "--model", "m"],
            vec!["config", "init", "--profile", "p", "--model", "m"],
            vec!["config", "init", "--profile", "p", "--endpoint", ENDPOINT],
            vec![
                "config",
                "init",
                "--profile",
                "p",
                "--credential",
                "provider",
            ],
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
            (
                vec!["config", "init", "--profile", "p", "--auth-dir", "x"],
                Command::ConfigInit,
            ),
            (
                vec![
                    "config",
                    "init",
                    "--profile",
                    "p",
                    "--endpoint",
                    ENDPOINT,
                    "--model",
                    "m",
                ],
                Command::ConfigInit,
            ),
            (
                vec![
                    "config",
                    "init",
                    "--profile",
                    "p",
                    "--credential",
                    "provider",
                    "--model",
                    "m",
                ],
                Command::ConfigInit,
            ),
            (
                vec![
                    "config",
                    "init",
                    "--profile",
                    "p",
                    "--credential",
                    "provider",
                    "--model",
                    "m",
                    "--extra-body",
                    "{\"provider\":{\"only\":[\"inference-net\"]}}",
                    "--default",
                ],
                Command::ConfigInit,
            ),
            (
                vec![
                    "config",
                    "init",
                    "--profile",
                    "p",
                    "--endpoint",
                    ENDPOINT,
                    "--model",
                    "m",
                    "--extra-body",
                    "{}",
                ],
                Command::ConfigInit,
            ),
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
