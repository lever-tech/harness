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
    mcp::{Failure as McpFailure, Launch, Servers},
    output,
    policy::{Action, Rules, Verdict},
    session::{self, Attempt, Outcome, PolicyRecord, Record},
    text,
    turn::{self, Event, Failure, Sink, Task},
    ui,
    wire::Effort,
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
/// Each command's words, usage, and handler. The usage is also the grammar:
/// every `--name` is an option and takes the value named after it in
/// capitals, `A|B` for a value of either kind. A bare option is required;
/// `(a | b)` takes exactly one of its options and `[a | b]` at most one.
/// Capitals after no option are values in that order, `[A]` an optional one;
/// after `--`, every argument is a value.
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
    (
        "serve",
        "[--config FILE] [--session ID|DIR] [--profile NAME] [--model ID] [--effort VALUE] [--name TEXT] [--bind ADDR] [--port N]",
        serve,
    ),
    (
        "policy check",
        "[--config FILE] [--profile NAME] TOOL TEXT",
        check,
    ),
    ("mcp tools", "[--config FILE] [SERVER]", tools),
    ("auth login", "[--auth-dir DIR] [--config FILE]", login),
    ("auth token", "[--auth-dir DIR] [--config FILE]", token),
    ("init", "[--config FILE] [--force]", init),
    ("config show", "[--config FILE] [--profile NAME]", show),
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
    spec: &'static (&'static str, &'static str, Handler),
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
            // A session that is not a path is an id under the sessions root.
            && (self.get("session")).is_none_or(|s| is_path(s) || session::valid_id(s))
            // The UI's stdin is its keyboard.
            && !(self.spec.0.is_empty() && self.get("prompt-file") == Some("-"))
            // A name is a label shown as written, like a profile name; an
            // empty one clears it, which `--name ""` cannot.
            && (self.get("name")).is_none_or(text::valid_label)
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
        "  lh --help\n  lh --version\n\nBare lh opens the terminal UI with a new session; --session resumes one,\nby id or by a path that starts with /, ./, ../ or ~/. run sends one\nmessage and stops at the first approval; --prompt-file - reads it from stdin.\nrun checks that an explicit --profile, --model or --effort change can send the\nconversation before recording it. UI previews show omitted reasoning counts or\nwhy the target cannot send. init writes the\ndefault config; config show prints what applies. serve answers one session over HTTP
for a browser on the same network, at --bind and --port. Policy rules are regexes that match a\ncall's whole text; the last match wins and a call none matches asks. policy check\nTOOL TEXT says which rule decides (TOOL is shell, mcp, or agent, whose text is the\nchild's profile); mcp tools lists each tool's state per profile.\nSessions keep their saved command launcher and host directory across config/profile
changes. To edit those fields, finish all work, close its views, edit the session
source, then reopen it. Session format 10 is required; older logs are not converted.
Rules are not a sandbox. See USAGE.md."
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
    // A session given by path runs without a sessions root.
    let sessions = Paths::discover().ok().map(|paths| paths.sessions);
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
    let clock = Clock::from_env();
    // Dropped when the turn ends, they stop the servers it started.
    let servers = Servers::new(clock.clone());
    let outcome = turn::run(
        &cfg,
        &Task::Prompt(prompt),
        &path,
        invocation.get("name"),
        &mut Sink {
            origin: None,
            emit: &mut emit,
            approve: None,
            ask: None,
            queued: None,
            servers: &servers,
            sessions: sessions.as_deref(),
            seen: None,
        },
        &cancel::CANCELLED,
        &clock,
    )?;
    if !json {
        // Escaped only for a terminal: a pipe or file gets the reply's
        // bytes, which no escape sequence can reach a screen through.
        match std::io::IsTerminal::is_terminal(&std::io::stdout()) {
            true => output::text(out, &answer)?,
            false => out.write_all(answer.as_bytes())?,
        }
        writeln!(out)?;
        out.flush()?;
        if outcome == Outcome::ApprovalRequired {
            writeln!(std::io::stderr(), "lh: approval_required")?;
        }
    }
    Ok(outcome)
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
        && let Some(note) = turn::apply(&cfg, session, &cancel::CANCELLED)?
    {
        let _ = writeln!(std::io::stderr(), "lh: profile {}: {note}", cfg.name);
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
/// effort fills in when none is given and the profile offers it.
fn start(path: &Path, paths: &Paths, invocation: &Invocation<'_>) -> Result<Config> {
    let newest = session::inventory(&paths.sessions, 16).ok();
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
/// The invocation's `--model` and `--effort` over the loaded profile.
fn apply(cfg: Result<Config>, invocation: &Invocation<'_>) -> Result<Config> {
    let mut cfg = cfg?;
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
            let quote = text::shell_word;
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
    let cfg = match (resumed, &session) {
        (Some(cfg), Some(session)) => applied(cfg, session, invocation)?,
        _ => start(&path, &paths, invocation)?,
    };
    let prompt = prompt(invocation)?;
    let _signals = Signals::install()?;
    let name = invocation.get("name").map(str::to_owned);
    let clock = Clock::from_env();
    ui::run(cfg, &path, &paths, session.as_deref(), name, prompt, clock)?;
    Ok(0)
}
/// The session `--session` names, if any: a directory when the value is a
/// path, else the id of one under the sessions root.
fn session(invocation: &Invocation<'_>) -> Result<Option<PathBuf>> {
    match invocation.get("session") {
        Some(dir) if is_path(dir) => {
            // A `~/` the shell left, as when quoted.
            let dir = match dir.strip_prefix("~/") {
                Some(rest) => (std::env::var_os("HOME").map(PathBuf::from))
                    .filter(|home| home.is_absolute())
                    .ok_or(Error::new("HomeUnavailable"))?
                    .join(rest),
                None => dir.into(),
            };
            Ok(Some(file::absolute(&dir)?))
        }
        Some(id) => {
            let sessions = Paths::discover()?.sessions;
            let found = session::find(&sessions, id);
            let unknown = || Error::new("UnknownSession").path(&sessions.join(id));
            Ok(Some(found.ok_or_else(unknown)?))
        }
        None => Ok(None),
    }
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
/// `auth token`: a fresh ChatGPT access token, for `api_key_command`.
fn token(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let _signals = Signals::install()?;
    let dir = auth_dir(invocation)?;
    let token = auth::chatgpt::credential(&client(invocation)?, &dir, &cancel::CANCELLED)?;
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
/// `serve`: the session over HTTP, for a browser on the same network. One
/// turn at a time, and the address it binds is the caller's to choose:
/// `0.0.0.0` would expose the session on every interface, a VPN among them.
fn serve(invocation: &Invocation<'_>, _: &mut dyn Write) -> Result<u8> {
    let paths = Paths::discover()?;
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
    server.run(bind(invocation)?)?;
    Ok(0)
}
/// Where `serve` listens: `--bind` and `--port`, loopback without them.
fn bind(invocation: &Invocation<'_>) -> Result<SocketAddr> {
    let host: IpAddr = invocation
        .get("bind")
        .unwrap_or("127.0.0.1")
        .parse()
        .map_err(|_| Error::new("InvalidArgument"))?;
    let port = match invocation.get("port") {
        Some(port) => port.parse().map_err(|_| Error::new("InvalidArgument"))?,
        None => crate::serve::PORT,
    };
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
        let mut environment = turn::scrub(std::env::vars_os(), &env, None);
        environment.retain(|(_, value)| !keys.iter().any(|key| *value == **key));
        let launch = Launch {
            program: &server.command.program,
            args: &server.command.args,
            cwd: &cfg.cwd,
            environment,
            logs: None,
        };
        let timeout = Duration::from_secs(cfg.file.command_timeout_s.0.into());
        let until = (clock.now() + timeout, &cancel::CANCELLED);
        let listed = running.tools(name, &launch, true, until);
        let tools = listed.map_err(|failure| {
            let why = match failure {
                McpFailure::Cancelled => return Error::new("Cancelled"),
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
    writeln!(out, "Next: check the profiles and their api_key_command.")?;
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
    #[test]
    fn a_session_is_a_directory_only_by_how_it_starts() {
        for dir in ["/s", "./s1", "../s", "~/s", "./a/b", "/tmp/x/child"] {
            assert!(is_path(dir), "{dir}");
        }
        // `PARENT/NAME` is a child's id.
        for id in ["s1", "a/b", "k7m2x9qd/review", ".s", "~s", "..s"] {
            assert!(!is_path(id) && session::valid_id(id), "{id}");
        }
    }
}
