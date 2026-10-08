//! Small explicit grammar; help and validation share the same command table.
use crate::{
    auth,
    cancel::{self, Signals},
    clock::Clock,
    config::{self, Config, Paths},
    error::{Error, Result},
    file,
    http::Client,
    last::Last,
    output,
    policy::{Action, Policy},
    session, text,
    turn::{self, Event, Outcome, Sink, Task},
    ui,
    wire::Effort,
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
};

type Handler = fn(&Invocation<'_>, &mut dyn Write) -> Result<u8>;
/// Each command's words, usage, and handler. The usage is also the grammar:
/// every `--name` is an option and takes the value named after it in
/// capitals. A bare option is required; `(a | b)` takes exactly one of its
/// options and `[a | b]` at most one.
const SPECS: &[(&str, &str, Handler)] = &[
    (
        "",
        "[--config FILE] [--session DIR | --session-id ID] [--profile NAME] [--model ID] [--effort VALUE] [--name TEXT]",
        tui,
    ),
    (
        "run",
        "--config FILE (--session DIR | --session-id ID) (--prompt TEXT | --prompt-file FILE | --stdin) [--profile NAME] [--model ID] [--effort VALUE] [--name TEXT] [--json]",
        headless,
    ),
    ("recover", "(--session DIR | --session-id ID)", recover),
    ("policy check", "--policy FILE --command TEXT", check),
    ("auth login", "--auth-dir DIR [--config FILE]", login),
    ("init", "[--config FILE]", init),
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
                    !next.is_empty() && next.bytes().all(|b| b.is_ascii_uppercase())
                });
            options.push((name, valued));
        }
        inside = (inside || opened) && !closed;
    }
    groups
}
struct Invocation<'a> {
    spec: &'static (&'static str, &'static str, Handler),
    options: BTreeMap<&'a str, &'a str>,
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
    /// The usage groups, then the values the usage line cannot express.
    fn valid(&self, groups: &[(bool, Vec<(&str, bool)>)]) -> bool {
        let given = |options: &[(&str, bool)]| options.iter().filter(|o| self.has(o.0)).count();
        (groups.iter())
            .all(|(required, options)| matches!((given(options), required), (1, _) | (0, false)))
            && (self.get("model")).is_none_or(|model| text::valid(model, 256))
            && (self.get("effort")).is_none_or(|effort| Effort::parse(effort).is_some())
            && (self.get("session-id")).is_none_or(session::valid_id)
            // A name is a label shown as written, like a profile name; an
            // empty one clears it, which `--name ""` cannot.
            && (self.get("name")).is_none_or(config::valid_name)
    }
}
/// The command whose words start `args`. Bare options open the UI.
fn spec(args: &[String]) -> Option<&'static (&'static str, &'static str, Handler)> {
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
    let invalid = || Error::new("InvalidInvocation");
    if args.len() > 32 {
        return Err(invalid());
    }
    let spec = spec(args).ok_or_else(invalid)?;
    let mut rest = &args[spec.0.split_whitespace().count()..];
    let mut invocation = Invocation {
        spec,
        options: BTreeMap::new(),
    };
    let groups = groups(spec.1);
    let options = groups.iter().flat_map(|(_, options)| options);
    while let Some((arg, tail)) = rest.split_first() {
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
    if !invocation.valid(&groups) {
        return Err(invalid());
    }
    Ok(invocation)
}
fn help(out: &mut dyn Write) -> Result<()> {
    writeln!(
        out,
        "lh — lever harness: streaming inference, policy-checked shell commands, and private logs\n"
    )?;
    for (words, usage, _) in SPECS {
        let space = if words.is_empty() { "" } else { " " };
        writeln!(out, "  lh {words}{space}{usage}")?;
    }
    writeln!(
        out,
        "  lh --help\n  lh --version\n\nBare lh opens the terminal UI with a new session; --session DIR or\n--session-id ID resumes one. run sends one message and stops at the first\napproval. recover drops a damaged last line of a session log, keeping a copy.\ninit writes a starter config. Policy matches command text; it is not\na sandbox. See README.md."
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
                writeln!(out, "{}", crate::NAME)?;
                Ok(0)
            }
            _ => {
                let invocation = parse(&args)?;
                (invocation.spec.2)(&invocation, &mut out)
            }
        }
    })()
    .unwrap_or_else(failure)
}
/// The prompt from `--prompt`, stdin, or `--prompt-file`.
fn prompt(invocation: &Invocation<'_>) -> Result<String> {
    let limit = crate::conversation::PROMPT_LIMIT;
    let bytes = if let Some(prompt) = invocation.get("prompt") {
        prompt.as_bytes().to_vec()
    } else if invocation.has("stdin") {
        file::read_all(std::io::stdin().lock(), limit)?
    } else {
        file::read(Path::new(invocation.required("prompt-file")), limit)?
    };
    if bytes.is_empty() || bytes.len() > limit {
        return Err(Error::new("InvalidPrompt"));
    }
    String::from_utf8(bytes).map_err(|_| Error::new("InvalidUtf8"))
}
fn run(invocation: &Invocation<'_>, out: &mut dyn Write, json: bool) -> Result<Outcome> {
    // Stdin remains under ordinary signal behavior until we own actual work.
    let prompt = prompt(invocation)?;
    let _signals = Signals::install()?;
    let cfg = load(Path::new(invocation.required("config")), invocation)?;
    // `--session DIR` or `--session-id ID`: grammatically one is required, so
    // the unwrap is an invariant, not a guess.
    let path = session(invocation)?.expect("required by grammar");
    // The name is a label shown, never sent; the grammar already refused an
    // invalid one. It is written beside the log once the session is open or
    // created, before any request: a session that does not match is not
    // renamed, and one the turn creates is named even if the turn fails.
    let name = invocation.get("name");
    // Text mode: the answer on stdout, anything the caller must act on
    // as JSON lines on stderr. A compaction's summary is not the answer.
    let mut compacting = false;
    let mut emit = |event: Event| -> Result<()> {
        if let (Event::Started { .. }, Some(name)) = (&event, name) {
            session::Meta::set_name(&path, Some(name))?;
        }
        if json {
            return output::json(out, &event);
        }
        match &event {
            Event::Compacting => compacting = true,
            Event::Compacted { .. } => compacting = false,
            _ => {}
        }
        match &event {
            Event::Text { content } if !compacting => output::text(out, content),
            Event::Started { .. }
            | Event::ApprovalRequired { .. }
            | Event::Warning { .. }
            | Event::Compacted { error: Some(_), .. }
            | Event::Attempt { error: Some(_), .. } => output::json(&mut std::io::stderr(), &event),
            _ => Ok(()),
        }
    };
    let outcome = turn::run(
        &cfg,
        &Task::Prompt(prompt),
        &path,
        &mut Sink {
            emit: &mut emit,
            approve: None,
            queued: None,
        },
        &cancel::CANCELLED,
        &Clock::from_env(),
    )?;
    if !json {
        writeln!(out)?;
        out.flush()?;
        if outcome == Outcome::ApprovalRequired {
            writeln!(std::io::stderr(), "lh: approval_required")?;
        }
    }
    Ok(outcome)
}
/// The configuration with the invocation's profile, model, and effort. The
/// strict selection: scripts need the same profile on every run.
fn load(path: &Path, invocation: &Invocation<'_>) -> Result<Config> {
    apply(
        Config::load(path, invocation.get("profile")),
        path,
        invocation,
    )
}
/// `load` for the UI, where a remembered profile fills in for a missing
/// default.
fn load_start(
    path: &Path,
    invocation: &Invocation<'_>,
    remembered: Option<&str>,
) -> Result<Config> {
    apply(
        Config::start(path, invocation.get("profile"), remembered),
        path,
        invocation,
    )
}
/// The invocation's `--model` and `--effort` over the loaded profile, and the
/// configuration's own reason when it does not parse.
fn apply(cfg: Result<Config>, path: &Path, invocation: &Invocation<'_>) -> Result<Config> {
    let mut cfg = cfg.inspect_err(|error| {
        if error.name() == "InvalidJson"
            && let Some(reason) = config::explain(path)
        {
            let _ = writeln!(std::io::stderr(), "lh: {reason}");
        }
    })?;
    if let Some(model) = invocation.get("model") {
        cfg.profile.model = model.into();
    }
    if let Some(effort) = invocation.get("effort").and_then(Effort::parse) {
        cfg.set_effort(effort)?;
    }
    // A coherent configuration is silent; a warning is a fact the user needs
    // once, on the same stderr the failures use, never a reason to stop.
    for warning in cfg.warnings() {
        let _ = writeln!(std::io::stderr(), "lh: warning: {warning}");
    }
    Ok(cfg)
}
fn failure(error: Error) -> u8 {
    let _ = writeln!(std::io::stderr(), "lh: {}", error.name());
    if cancel::check(&cancel::CANCELLED).is_err() {
        return 130;
    }
    match error.name() {
        "InvalidInvocation" => 2,
        "Cancelled" => 130,
        _ => 1,
    }
}
fn tui(invocation: &Invocation<'_>, _: &mut dyn Write) -> Result<u8> {
    ui::require_terminal()?;
    let paths = Paths::discover()?;
    let given = invocation.get("config").map(Path::new);
    let path = file::absolute(given.unwrap_or(&paths.config))?;
    let last = Last::load(&paths.last);
    let mut cfg = match load_start(&path, invocation, last.profile.as_deref()) {
        Err(error) if error.name() == "FileNotFound" && given.is_none() => {
            let hint = format!(
                "lh: no config at {}; create one with: lh init\n",
                path.display()
            );
            output::text(&mut std::io::stderr(), &hint)?;
            return Err(Error::new("MissingConfiguration"));
        }
        result => result?,
    };
    let session = session(invocation)?;
    let _signals = Signals::install()?;
    // An explicit effort wins; else the one used last, when the profile
    // offers it. The profile's own setting applies otherwise.
    let mut effort = invocation.get("effort").and_then(Effort::parse);
    if effort.is_none()
        && let Some(remembered) = last.effort
        && cfg.efforts().contains(&remembered)
    {
        cfg.profile.reasoning_effort = Some(remembered);
        effort = Some(remembered);
    }
    let name = invocation.get("name").map(str::to_owned);
    // Where `:cd` last moved the working directory, when the configuration
    // names none: a new session then starts there, and the UI remembers it
    // again. A resumed session still adopts its own recorded directory.
    if cfg.file.cwd.is_none()
        && let Some(cwd) = last.cwd
        && cwd.is_dir()
    {
        cfg.cwd = cwd;
    }
    let clock = Clock::from_env();
    ui::run(cfg, &path, &paths, session.as_deref(), effort, name, clock)?;
    Ok(0)
}
/// The session `--session` or `--session-id` names, if any.
fn session(invocation: &Invocation<'_>) -> Result<Option<PathBuf>> {
    match (invocation.get("session"), invocation.get("session-id")) {
        (Some(dir), _) => Ok(Some(file::absolute(Path::new(dir))?)),
        (_, Some(id)) => {
            let path = Paths::discover()?.sessions.join(id);
            if !std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir()) {
                return Err(Error::new("UnknownSession"));
            }
            Ok(Some(path))
        }
        _ => Ok(None),
    }
}
/// `recover`: what was dropped, and the calls left without a result.
fn recover(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let path = session(invocation)?.expect("required by grammar");
    let _signals = Signals::install()?;
    let recovery = session::recover(&path, &cancel::CANCELLED)?;
    let (line, error) = (recovery.line, recovery.error.name());
    let Some(saved) = recovery.saved else {
        writeln!(
            std::io::stderr(),
            "lh: line {line} does not load ({error}); later lines depend on it"
        )?;
        return Err(Error::new("DamagedSession"));
    };
    writeln!(
        out,
        "Dropped line {line} ({error}). The log as it was is {saved}."
    )?;
    let pending = recovery.history.transcript.pending().len();
    if pending > 0 {
        writeln!(
            out,
            "Calls without a result: {pending}. They may have run; the next turn records them as interrupted."
        )?;
    }
    out.flush()?;
    Ok(0)
}
fn login(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let _signals = Signals::install()?;
    // The configuration's proxy and CA reach login too.
    let (ca, proxy_env) = match invocation.get("config") {
        Some(path) => Config::transport(Path::new(path))?,
        None => (None, false),
    };
    auth::chatgpt::login(
        &Client::new(ca.as_deref(), proxy_env, Clock::from_env())?,
        Path::new(invocation.required("auth-dir")),
        out,
        &cancel::CANCELLED,
    )?;
    Ok(0)
}
/// `run`: exit 0 when done, 4 when a call awaits approval.
fn headless(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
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
/// `policy check`: exit 0 for allow, 3 for deny, 4 for ask.
fn check(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let path = invocation.required("policy");
    let decision = Policy::load(Path::new(path))?.evaluate(invocation.required("command"))?;
    let report = json!({"version":1,"type":"policy","source":path,"decision":decision});
    output::json(out, &report)?;
    Ok(match decision.action {
        Action::Allow => 0,
        Action::Deny => 3,
        Action::Ask => 4,
    })
}
fn init(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let path = match invocation.get("config").map(Path::new) {
        Some(path) => file::absolute(path)?,
        None => Paths::discover()?.config,
    };
    let policy = config::init(&path)?;
    writeln!(
        out,
        "Wrote {} and {}.\nNext: set the model and api_key_command in the config.",
        path.display(),
        policy.display()
    )?;
    out.flush()?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_invocation_is_tui_without_changing_headless_grammar() {
        assert_eq!(parse(&[]).unwrap().spec.0, "");
        let args = ["--config", "custom.json", "--session", "existing"].map(String::from);
        let invocation = parse(&args).unwrap();
        assert_eq!(invocation.spec.0, "");
        assert_eq!(invocation.get("session"), Some("existing"));
        assert!(parse(&["--json".into()]).is_err());
    }
    #[test]
    fn usage_lines_are_the_grammar() {
        let one = |name, valued| vec![(name, valued)];
        assert_eq!(
            groups(SPECS[1].1),
            [
                (true, one("config", true)),
                (true, vec![("session", true), ("session-id", true)]),
                (
                    true,
                    vec![("prompt", true), ("prompt-file", true), ("stdin", false)]
                ),
                (false, one("profile", true)),
                (false, one("model", true)),
                (false, one("effort", true)),
                (false, one("name", true)),
                (false, one("json", false)),
            ]
        );
        let args = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
        let line = args("run --config x --session s --stdin --json");
        let run = parse(&line).unwrap();
        assert!(run.has("stdin") && run.has("json") && run.get("session") == Some("s"));
        // `run` names its session like the UI does, with the same grammar.
        let named = args("run --config x --session s --prompt a --name parser");
        let named = parse(&named).unwrap();
        assert_eq!(named.get("name"), Some("parser"));
        // Either names the session; both at once is refused, as in the UI.
        let by_id = args("run --config x --session-id abc_DEF-123 --stdin");
        let by_id = parse(&by_id).unwrap();
        assert_eq!(by_id.get("session-id"), Some("abc_DEF-123"));
        assert!(
            parse(&args(
                "run --config x --session s --session-id abc_DEF-123 --stdin"
            ))
            .is_err()
        );
        // A value is never empty, so no option can pass one to clear a name.
        assert!(parse(&args("run --config x --session s --prompt a --name")).is_err());
    }
    #[test]
    fn grammar_rejects_ambiguity() {
        let args = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
        for line in [
            "run",
            "run --config x --session s --prompt a --stdin",
            "run --config x --session s",
            "run --config x --session s --prompt a --effort maximum",
            "auth login",
            "auth login --method device",
            "init --profile p",
            "init extra",
            "session inspect",
            "auth status --auth-dir x",
            "models --auth-dir x",
            "--effort extreme",
            "--session x --session-id y",
            "--session-id a/b",
            "--session-id ..",
            "--name",
            "--help --json",
        ] {
            assert!(parse(&args(line)).is_err(), "{line}");
        }
        for (line, expected) in [
            ("--profile p", ""),
            ("auth login --auth-dir x", "auth login"),
            ("auth login --auth-dir x --config c", "auth login"),
            ("init", "init"),
            ("init --config x.json", "init"),
            ("--effort high", ""),
            ("--session-id abc_DEF-123", ""),
            (
                "run --config x --session s --prompt a --effort default",
                "run",
            ),
        ] {
            assert_eq!(parse(&args(line)).unwrap().spec.0, expected, "{line}");
        }
    }
}
