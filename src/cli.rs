//! Small explicit grammar; help and validation share the same command table.
use crate::{
    auth,
    cancel::{self, Signals},
    clock::Clock,
    config::{self, Config, Paths},
    conversation::Role,
    error::{Error, Fact, Result},
    file,
    http::Client,
    output,
    policy::{self, Action},
    session::{self, Attempt, PolicyRecord, Record},
    text,
    turn::{self, Event, Failure, Outcome, Sink, Task},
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
/// capitals, `A|B` for a value of either kind. A bare option is required;
/// `(a | b)` takes exactly one of its options and `[a | b]` at most one.
const SPECS: &[(&str, &str, Handler)] = &[
    (
        "",
        "[--config FILE] [--session ID|DIR] [--prompt TEXT | --prompt-file FILE] [--profile NAME] [--model ID] [--effort VALUE] [--name TEXT]",
        tui,
    ),
    (
        "run",
        "[--config FILE] --session ID|DIR (--prompt TEXT | --prompt-file FILE) [--profile NAME] [--model ID] [--effort VALUE] [--name TEXT] [--json]",
        headless,
    ),
    ("policy check", "[--config FILE] --command TEXT", check),
    ("auth login", "--auth-dir DIR [--config FILE]", login),
    ("auth token", "--auth-dir DIR [--config FILE]", token),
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
                    !next.is_empty() && next.bytes().all(|b| b.is_ascii_uppercase() || b == b'|')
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
            // A session with no `/` is an id under the sessions root.
            && (self.get("session")).is_none_or(|s| s.contains('/') || session::valid_id(s))
            // The UI's stdin is its keyboard.
            && !(self.spec.0.is_empty() && self.get("prompt-file") == Some("-"))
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
        "lh — lever harness: streaming inference, rule-checked shell commands, and private logs\n"
    )?;
    for (words, usage, _) in SPECS {
        let space = if words.is_empty() { "" } else { " " };
        writeln!(out, "  lh {words}{space}{usage}")?;
    }
    writeln!(
        out,
        "  lh --help\n  lh --version\n\nBare lh opens the terminal UI with a new session; --session resumes one,\nby id or by a path with a /. run sends one message and stops at the\nfirst approval; --prompt-file - reads it from stdin. init writes a\nstarter config. Command rules match leading words; anything lh cannot\nread asks. They are not a sandbox. See README.md."
    )?;
    out.flush()?;
    Ok(())
}
pub fn main() -> u8 {
    // The config named, for a hint that reopens the session.
    let mut config = None;
    let result = (|| {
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
                config = invocation.get("config").map(str::to_owned);
                (invocation.spec.2)(&invocation, &mut out)
            }
        }
    })();
    result.unwrap_or_else(|error| failure(error, config.as_deref()))
}
/// The prompt from `--prompt` or `--prompt-file`, where `-` is stdin, if any.
fn prompt(invocation: &Invocation<'_>) -> Result<Option<String>> {
    let limit = crate::conversation::PROMPT_LIMIT;
    let bytes = match (invocation.get("prompt"), invocation.get("prompt-file")) {
        (Some(prompt), _) => prompt.as_bytes().to_vec(),
        (_, Some("-")) => file::read_all(std::io::stdin().lock(), limit)?,
        (_, Some(path)) => file::read(Path::new(path), limit)?,
        _ => return Ok(None),
    };
    if bytes.is_empty() || bytes.len() > limit {
        return Err(Error::new("InvalidPrompt"));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| Error::new("InvalidUtf8"))
}
/// One turn, and whether its `done` record was printed.
fn run(invocation: &Invocation<'_>, out: &mut dyn Write, json: bool) -> (Result<Outcome>, bool) {
    let mut done = false;
    let result = turn_once(invocation, out, json, &mut done);
    (result, done)
}
fn turn_once(
    invocation: &Invocation<'_>,
    out: &mut dyn Write,
    json: bool,
    done: &mut bool,
) -> Result<Outcome> {
    // Stdin remains under ordinary signal behavior until we own actual work.
    let prompt = prompt(invocation)?.expect("required by grammar");
    let _signals = Signals::install()?;
    let path = session(invocation)?.expect("required by grammar");
    let cfg = load(&config_path(invocation)?, &path, invocation)?;
    // Text mode: the final reply on stdout once the turn ends, anything the
    // caller must act on as JSON lines on stderr. A reply that calls tools is
    // progress, and a compaction's summary is not the answer.
    let (mut compacting, mut answer) = (false, String::new());
    let mut emit = |event: Event| -> Result<()> {
        *done |= matches!(event, Event::Record(Record::Done { .. }));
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
    let outcome = turn::run(
        &cfg,
        &Task::Prompt(prompt),
        &path,
        invocation.get("name"),
        &mut Sink {
            emit: &mut emit,
            approve: None,
            queued: None,
        },
        &cancel::CANCELLED,
        &Clock::from_env(),
    )?;
    if !json {
        output::text(out, &answer)?;
        writeln!(out)?;
        out.flush()?;
        if outcome == Outcome::ApprovalRequired {
            writeln!(std::io::stderr(), "lh: approval_required")?;
        }
    }
    Ok(outcome)
}
/// The configuration for a turn in `session`, with the invocation's profile,
/// model, and effort. A session that exists continues as it began; a new one
/// takes the strict selection: scripts need the same profile on every run.
fn load(path: &Path, session: &Path, invocation: &Invocation<'_>) -> Result<Config> {
    let profile = invocation.get("profile");
    let cfg = match missing(turn::resume(path, session, profile, true), path, invocation)? {
        Some(cfg) => Ok(cfg),
        None => Config::load(path, profile),
    };
    apply(missing(cfg, path, invocation), invocation)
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
            if error.name() == "FileNotFound" && !invocation.has("config") && !path.exists() =>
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
/// last settings fill in: its profile when the config names no default, and
/// its effort when none is given and the profile offers it.
fn start(path: &Path, paths: &Paths, invocation: &Invocation<'_>) -> Result<Config> {
    let newest = session::inventory(&paths.sessions, 16).ok();
    let last = newest.and_then(|list| list.entries.into_iter().find_map(|e| e.settings));
    let remembered = last.as_ref().map(|settings| settings.profile.as_str());
    let cfg = Config::start(path, invocation.get("profile"), remembered);
    let mut cfg = apply(missing(cfg, path, invocation), invocation)?;
    if let Some(effort) = last.and_then(|settings| settings.effort)
        && invocation.get("effort").is_none()
        && cfg.efforts().contains(&effort)
    {
        cfg.set_effort(effort)?;
    }
    Ok(cfg)
}
/// The invocation's `--model` and `--effort` over the loaded profile.
fn apply(cfg: Result<Config>, invocation: &Invocation<'_>) -> Result<Config> {
    let mut cfg = cfg?;
    if let Some(model) = invocation.get("model") {
        // A session keeps its model.
        if cfg.continues.is_some() && model != cfg.profile.model {
            return Err(Error::new("SessionConfigMismatch").field("model"));
        }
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
/// The error's name and the facts that locate it; with `LH_DEBUG` set, also
/// where in lh it was made.
fn failure(error: Error, config: Option<&str>) -> u8 {
    let debug = std::env::var_os("LH_DEBUG").is_some();
    let _ = writeln!(std::io::stderr(), "lh: {}", error.report(debug));
    for fact in error.facts() {
        if let Fact::Files(dir) = fact {
            let quote = crate::ui::quote;
            let config = config.map(|c| format!("--config {} ", quote(c)));
            let dir = quote(&dir.to_string_lossy());
            let _ = writeln!(
                std::io::stderr(),
                "lh: the conversation holds files: open it with `lh {}--session {dir}` and remove them with Esc",
                config.unwrap_or_default()
            );
        }
    }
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
    let cfg = match resumed {
        Some(cfg) => apply(Ok(cfg), invocation)?,
        None => start(&path, &paths, invocation)?,
    };
    let prompt = prompt(invocation)?;
    let _signals = Signals::install()?;
    let name = invocation.get("name").map(str::to_owned);
    let clock = Clock::from_env();
    ui::run(cfg, &path, &paths, session.as_deref(), name, prompt, clock)?;
    Ok(0)
}
/// The session `--session` names, if any: a directory when it has a `/`,
/// else the id of one under the sessions root.
fn session(invocation: &Invocation<'_>) -> Result<Option<PathBuf>> {
    match invocation.get("session") {
        Some(dir) if dir.contains('/') => Ok(Some(file::absolute(Path::new(dir))?)),
        Some(id) => {
            let path = Paths::discover()?.sessions.join(id);
            if !std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir()) {
                return Err(Error::new("UnknownSession").path(&path));
            }
            Ok(Some(path))
        }
        None => Ok(None),
    }
}
/// A client with the proxy and CA of the configuration `--config` names.
fn client(invocation: &Invocation<'_>) -> Result<Client> {
    let file = invocation
        .get("config")
        .map(|path| Config::file(Path::new(path)));
    let (ca, proxy_env) = file
        .transpose()?
        .map_or((None, false), |f| (f.ca_file, f.proxy_env));
    Client::new(ca.as_deref(), proxy_env, Clock::from_env())
}
/// `auth token`: a fresh ChatGPT access token, for `api_key_command`.
fn token(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let _signals = Signals::install()?;
    let dir = Path::new(invocation.required("auth-dir"));
    let token = auth::chatgpt::credential(&client(invocation)?, dir, &cancel::CANCELLED)?;
    writeln!(out, "{token}")?;
    out.flush()?;
    Ok(0)
}
fn login(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let _signals = Signals::install()?;
    auth::chatgpt::login(
        &client(invocation)?,
        Path::new(invocation.required("auth-dir")),
        out,
        &cancel::CANCELLED,
    )?;
    Ok(0)
}
/// `run`: exit 0 when done, 4 when a call awaits approval.
fn headless(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let json = invocation.has("json");
    let (result, done) = run(invocation, out, json);
    // Exactly one `done` ends every JSON run, even one that never started.
    if json && !done {
        output::json(out, &Event::Record(Record::done(&result, 0)))?;
    }
    Ok(match result? {
        Outcome::ApprovalRequired => 4,
        Outcome::Completed => 0,
    })
}
/// `policy check`: exit 0 for allow, 3 for deny, 4 for ask.
fn check(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let path = config_path(invocation)?;
    let file = missing(Config::file(&path), &path, invocation)?;
    let decision = policy::evaluate(invocation.required("command"), &file.allow, &file.deny)?;
    let source = invocation
        .get("config")
        .map_or(path.to_string_lossy(), Into::into);
    let report = json!({"version":1,"type":"policy","source":source,"decision":decision});
    output::json(out, &report)?;
    Ok(match decision {
        Action::Allow => 0,
        Action::Deny => 3,
        Action::Ask => 4,
    })
}
fn init(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let path = config_path(invocation)?;
    config::init(&path)?;
    writeln!(
        out,
        "Wrote {}.\nNext: set the model and api_key_command in the config.",
        path.display()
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
        let args = ["--config", "custom.json", "--session", "./existing"].map(String::from);
        let invocation = parse(&args).unwrap();
        assert_eq!(invocation.spec.0, "");
        assert_eq!(invocation.get("session"), Some("./existing"));
        assert!(parse(&["--json".into()]).is_err());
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
                (false, one("json", false)),
            ]
        );
        let args = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
        let line = args("run --config x --session ./s --prompt-file - --json");
        let run = parse(&line).unwrap();
        assert!(run.get("prompt-file") == Some("-") && run.has("json"));
        // `run` names its session like the UI does, with the same grammar.
        let named = args("run --config x --session ./s --prompt a --name parser");
        let named = parse(&named).unwrap();
        assert_eq!(named.get("name"), Some("parser"));
        // A session without a `/` is an id, so it must be one.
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
            "auth login",
            "auth login --method device",
            "auth token",
            "policy check --policy p --command ls",
            "init --profile p",
            "init extra",
            "session inspect",
            "auth status --auth-dir x",
            "models --auth-dir x",
            "--effort extreme",
            "--session x --session y",
            "--session-id x",
            "--session .",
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
            ("policy check --config c --command ls", "policy check"),
            ("init", "init"),
            ("init --config x.json", "init"),
            ("--effort high", ""),
            ("--session abc_DEF-123", ""),
            ("--session a/b", ""),
            (
                "run --config x --session ./s --prompt a --effort default",
                "run",
            ),
        ] {
            assert_eq!(parse(&args(line)).unwrap().spec.0, expected, "{line}");
        }
    }
}
