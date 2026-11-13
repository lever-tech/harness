//! A small explicit grammar: help and validation share one command table.
mod attach;
mod control;
mod daemon;
mod help;
mod run;
mod scripted;
mod setup;
use help::*;
use lh_config::roff;
use lh_core::error::{Error, Fact, Result};
use lh_core::event::{Event, Task};
use lh_core::record::Failure;
use lh_core::{conversation::Role, error::Class, text};
use lh_core::{
    policy::Action, policy::Rules, policy::Verdict, record::Attempt, record::Outcome,
    record::PolicyRecord, record::Record, wire::Effort,
};
use lh_host::view;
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
use lh_tui as ui;
use scripted::Run;
use setup::*;
/// The binary's own detached `__runtime`; unit tests, which have none, serve
/// from a thread. Cargo unifies dev features into the integration-test binary,
/// so `testing` must not choose this.
#[cfg(not(test))]
const START: lh_host::client::Start = lh_host::client::spawn;
#[cfg(test)]
const START: lh_host::client::Start = lh_runtime::START;
use serde_json::json;
use std::{
    collections::BTreeMap,
    io::Write,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

type Spec = (&'static str, &'static str, &'static str, Handler);
type Handler = fn(&Invocation<'_>, &mut dyn Write) -> Result<u8>;
/// Each command's words, usage, one-line purpose, and handler.
/// The usage is also the grammar: `--name` is an option taking the value named
/// in capitals, and `A|B` takes either kind. A bare option is required,
/// `(a | b)` exactly one of them, `[a | b]` at most one. Capitals after no
/// option are ordered values, `[A]` optional; after `--` all are values.
const SPECS: &[Spec] = &[
    (
        "",
        "[--config FILE] [--session ID|DIR|NAME] [--prompt TEXT | --prompt-file FILE] [--profile NAME] [--model ID] [--effort VALUE] [--name TEXT] [--auto]",
        "open the terminal UI in a new session, or in the one --session names",
        tui,
    ),
    (
        "run",
        "[--config FILE] [--state-dir DIR] --session ID|DIR|NAME (--prompt TEXT | --prompt-file FILE) [--profile NAME] [--model ID] [--effort VALUE] [--name TEXT] [--auto] [--json]",
        "print one reply, stopping at approval; --session new creates a session",
        headless,
    ),
    (
        "daemon",
        "[--config FILE] [--state-dir DIR]",
        "own sessions on a private socket until terminated",
        daemon::run,
    ),
    (
        "attach",
        "[--config FILE] [--state-dir DIR] [--session ID] [--profile NAME] [--auto]",
        "open the terminal on a session the daemon holds, a new one unless --session names it",
        attach::run,
    ),
    (
        "status",
        "[--config FILE | --no-config] --session ID|DIR|NAME",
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
        "[--config FILE | --no-config] --target TOKEN",
        "request cancellation of the observed run and print JSON",
        control::cancel,
    ),
    (
        "serve",
        "[--config FILE] [--session ID|DIR|NAME] [--profile NAME] [--model ID] [--effort VALUE] [--name TEXT] [--auto] [--bind ADDR] [--port N] [--socket PATH] [--origin URL]",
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
/// A usage line's groups: whether one is required, plus each option's name
/// and whether it takes a value.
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
    options: BTreeMap<&'a str, &'a str>,
    values: Vec<&'a str>,
    listen: SocketAddr,
}
impl<'a> Invocation<'a> {
    fn get(&self, key: &str) -> Option<&'a str> {
        self.options.get(key).copied()
    }
    fn has(&self, key: &str) -> bool {
        self.options.contains_key(key)
    }
    /// Reject the exact option/group that failed, with its command's usage.
    fn validate(&self, groups: &[(bool, Vec<(&str, bool)>)]) -> Result<()> {
        for (required, options) in groups {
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
        for (key, valid) in [
            (
                "model",
                self.get("model")
                    .is_none_or(|value| text::valid(value, 256)),
            ),
            (
                "effort",
                self.get("effort")
                    .is_none_or(|value| Effort::parse(value).is_some()),
            ),
            (
                "session",
                self.get("session").is_none_or(session::id::valid_argument),
            ),
            ("name", self.get("name").is_none_or(text::valid_label)),
            (
                "prompt-file",
                !(self.spec.0.is_empty() && self.get("prompt-file") == Some("-")),
            ),
        ] {
            if !valid {
                return Err(invalid(
                    &format!("--{key} {}", self.get(key).unwrap_or_default()),
                    Some(self.spec),
                ));
            }
        }
        if self.has("socket") != self.has("origin") {
            return Err(invalid(
                "--socket and --origin must be paired",
                Some(self.spec),
            ));
        }
        if self.has("socket") && (self.has("bind") || self.has("port")) {
            return Err(invalid(
                "--socket conflicts with --bind/--port",
                Some(self.spec),
            ));
        }
        Ok(())
    }
}
fn invalid(argument: &str, spec: Option<&Spec>) -> Error {
    let usage = spec.map_or_else(
        || "lh [COMMAND] [OPTIONS]; lh --help".to_owned(),
        |(words, usage, ..)| format!("lh {words} {usage}"),
    );
    Error::new(Error::INVALID_INVOCATION)
        .with(Fact::Detail("argument", argument.into()))
        .with(Fact::Detail("usage", usage))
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
    if args.len() > 32 {
        return Err(invalid("too many arguments (maximum 32)", spec(args)));
    }
    let spec = spec(args).ok_or_else(|| invalid(args.first().map_or("", String::as_str), None))?;
    let mut rest = &args[spec.0.split_whitespace().count()..];
    let mut invocation = Invocation {
        spec,
        options: BTreeMap::new(),
        values: Vec::new(),
        listen: SocketAddr::from(([127, 0, 0, 1], lh_serve::PORT)),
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
                return Err(invalid(arg, Some(spec)));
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
        if invocation.options.insert(name, value).is_some() {
            return Err(invalid(arg, Some(spec)));
        }
        rest = tail;
    }
    let required = positionals.iter().filter(|(_, required)| *required).count();
    invocation.validate(&groups)?;
    if invocation.values.len() < required {
        return Err(invalid(positionals[invocation.values.len()].0, Some(spec)));
    }
    if let Some(host) = invocation.get("bind") {
        invocation.listen.set_ip(
            host.parse()
                .map_err(|_| invalid(&format!("--bind {host}"), Some(spec)))?,
        );
    }
    if let Some(port) = invocation.get("port") {
        invocation.listen.set_port(
            port.parse()
                .map_err(|_| invalid(&format!("--port {port}"), Some(spec)))?,
        );
    }
    Ok(invocation)
}
pub fn main() -> u8 {
    // The config named, for a hint that reopens the session.
    let mut config = None;
    let result = (|| {
        let raw: Vec<_> = std::env::args_os().skip(1).collect();
        // Private host paths are Unix bytes: a state root must not go through the
        // user-facing UTF-8 command grammar.
        if let [command, option, root] = raw.as_slice()
            && command == "__runtime"
            && option == "--root"
        {
            lh_runtime::main(Path::new(root))?;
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
fn tui(invocation: &Invocation<'_>, _: &mut dyn Write) -> Result<u8> {
    ui::require_terminal()?;
    // Read before anything is recorded: a prompt that cannot be read
    // changes nothing.
    let prompt = prompt(invocation)?;
    let paths = Paths::discover()?;
    let path = config_path(invocation)?;
    let session = session(invocation)?;
    // A missing config fails before the screen is taken; its other checks
    // overlap the first frame.
    if !path.try_exists()? {
        missing::<()>(Err(Error::new(Error::FILE_NOT_FOUND)), &path, invocation)?;
    }
    let _signals = Signals::install()?;
    let name = invocation.get("name").map(str::to_owned);
    let clock = Clock::from_env();
    ui::run(
        || prepare(&path, session.as_deref(), &paths, invocation, false),
        &path,
        &paths,
        session.as_deref(),
        name,
        prompt,
        clock,
    )?;
    Ok(0)
}
/// The session `--session` names, if any: a directory when the value is a
/// path, else the id of one under the sessions root.
fn session(invocation: &Invocation<'_>) -> Result<Option<PathBuf>> {
    let Some(argument) = invocation.get("session") else {
        return Ok(None);
    };
    let sessions = config::state_root()?.join("sessions");
    if invocation.spec.0 == "run" && argument == "new" {
        for _ in 0..16 {
            let path = sessions.join(session::id::new_id()?);
            if !path.try_exists()? {
                return Ok(Some(path));
            }
        }
        return Err(Error::new("SessionIdLimit"));
    }
    session::id::locate(&sessions, argument).map(Some)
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
    if std::env::var_os("LH_SPINE").is_some_and(|value| value == "1") {
        return run::run(invocation, out);
    }
    let json = invocation.has("json");
    let mut run = Run::default();
    let result = run.execute(invocation, out, json);
    if json
        && !run.done
        && let Err(error) = &result
    {
        if run.may_run {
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
            Ok(()) => exit_code(&error),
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
        Local(lh_serve::Local),
        Private(lh_serve::Private),
    }
    let paths = Paths::discover()?;
    let ingress = match (invocation.get("socket"), invocation.get("origin")) {
        (Some(socket), Some(origin)) => {
            Ingress::Private(lh_serve::Private::bind(Path::new(socket), origin)?)
        }
        _ => Ingress::Local(lh_serve::Local::bind(
            paths.sessions.parent().ok_or(Error::new("InvalidPath"))?,
            bind(invocation)?,
        )?),
    };
    let path = config_path(invocation)?;
    let session = session(invocation)?;
    let (cfg, inspection) = prepare(&path, session.as_deref(), &paths, invocation, false)?;
    let name = invocation.get("name").map(str::to_owned);
    let clock = Clock::from_env();
    let server = lh_serve::Serve::new(
        cfg,
        &path,
        &paths.sessions,
        session.as_deref(),
        name,
        clock,
        START,
    )?;
    drop(inspection);
    match ingress {
        Ingress::Private(private) => server.run_socket(private)?,
        Ingress::Local(local) => server.run(local)?,
    }
    Ok(0)
}
/// Where `serve` listens: `--bind` and `--port`, loopback without them.
fn bind(invocation: &Invocation<'_>) -> Result<SocketAddr> {
    let host = invocation.listen.ip();
    let standard = match host {
        IpAddr::V4(ip) => ip == std::net::Ipv4Addr::LOCALHOST,
        IpAddr::V6(ip) => ip == std::net::Ipv6Addr::LOCALHOST,
    };
    if !standard {
        return Err(Error::new("UnsafeBind"));
    }
    let port = invocation.listen.port();
    if port == 80 {
        return Err(Error::new("InvalidArgument"));
    }
    Ok(SocketAddr::new(host, port))
}
/// `policy check`: which rule decides `TEXT` for `TOOL` (`shell`, `mcp` or
/// `agent`), with the profile's policy. Exit 0 for allow, 3 for deny, 4 for ask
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
    let running = Servers::new(clock.clone());
    for (name, server) in servers {
        let cfg = offering(name).expect("offered");
        let launch = match &server.transport {
            lh_config::layer::McpTransport::Stdio(command) => Some(Launch {
                program: &command.program,
                args: &command.args,
                environment: cfg.variables.as_slice().to_vec(),

                directory: None,
                logs: None,
            }),
            lh_config::layer::McpTransport::Http(_) => None,
        };
        let target = match (&launch, &server.transport) {
            (Some(launch), _) => lh_host::mcp::Target::Stdio(launch),
            (_, lh_config::layer::McpTransport::Http(remote)) => lh_host::mcp::Target::Http(remote),
            _ => unreachable!("transport and launch agree"),
        };
        // A list of this server runs for its own deadline, as one in a turn.
        let seconds = server
            .timeout_s
            .map_or(cfg.file.command_timeout_s.0, |own| own.0);
        let timeout = Duration::from_secs(seconds.into());
        let until = (clock.now() + timeout, &cancel::CANCELLED);
        let listed = running.tools(name, target, true, until);
        let tools = listed.map_err(|failure| {
            let why = match failure {
                McpFailure::Cancelled => return Error::new(Error::CANCELLED),
                McpFailure::Timeout => format!("no list within {}s", timeout.as_secs()),
                McpFailure::Oversized(_) => "its answer was past the size lh keeps".into(),
                McpFailure::Failed(why) => why,
                McpFailure::Incompatible(kind) => kind.message(),
            };
            let server = Fact::Detail("server", name.to_string());
            Error::new("ServerFailed")
                .with(server)
                .with(Fact::Detail("because", why))
        })?;
        // A catalog that did not fit says so, as a turn's list does.
        if tools.dropped > 0 {
            let (word, verb) = match tools.dropped {
                1 => ("tool", "was"),
                _ => ("tools", "were"),
            };
            let left = format!("{} more {word} {verb} too large to keep", tools.dropped);
            output::text(out, &format!("{} · {left}\n", &**name))?;
        }
        for tool in tools.tools.iter() {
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
mod tests;
