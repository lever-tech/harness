//! Native MCP commands: explicit listing and private profile-scoped sign-in.
use super::{Invocation, config_path, missing};
use lh_core::{
    error::{Error, Fact, Result},
    policy::{Rules, Verdict},
};
use lh_host::{
    cancel::{self, Signals},
    clock::Clock,
    config::Config,
    mcp::{self, Failure as McpFailure, Launch, Servers},
    output,
};
use serde_json::{Map, Value, json};
use std::{io::Write, time::Duration};

fn configured<'a>(invocation: &Invocation<'a>) -> Result<(Config, &'a str)> {
    let path = config_path(invocation)?;
    let config = missing(
        Config::load(&path, invocation.get("profile"), None),
        &path,
        invocation,
    )?;
    let name = invocation.values[0];
    if !config.profile.servers().contains(&name) {
        return Err(Error::new("UnknownServer"));
    }
    match config.profile.mcp_servers.get(name).map(|s| &s.transport) {
        Some(lh_config::layer::McpTransport::Http(remote)) if remote.oauth.is_some() => {
            Ok((config, name))
        }
        _ => Err(Error::new("McpOAuthNotConfigured")),
    }
}

pub(super) fn login(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let (config, name) = configured(invocation)?;
    // The URL and callback state belong to the person's controlling terminal,
    // never captured stdout, a tool result, or a child process's argv.
    let mut terminal = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|_| Error::new("McpLoginRequiresTerminal"))?;
    let _signals = Signals::install()?;
    let clock = Clock::from_env();
    let until = (clock.now() + Duration::from_secs(300), &cancel::CANCELLED);
    mcp::login(&config, name, &clock, until, &mut terminal)?;
    writeln!(out, "Signed in to {name}.")?;
    Ok(0)
}

pub(super) fn logout(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let (config, name) = configured(invocation)?;
    let _signals = Signals::install()?;
    let clock = Clock::from_env();
    let until = (clock.now() + Duration::from_secs(30), &cancel::CANCELLED);
    mcp::logout(&config, name, &clock, until)?;
    writeln!(out, "Signed out of {name}.")?;
    Ok(0)
}

/// `mcp tools`: each tool of each server a profile offers, or of `SERVER`,
/// and what every profile (or `--profile`) does with a call to it: hidden, or
/// its policy's decision. A server no profile offers is never started.
pub(super) fn tools(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let path = config_path(invocation)?;
    let cfgs = match invocation.get("profile") {
        Some(profile) => vec![missing(
            Config::load(&path, Some(profile), None),
            &path,
            invocation,
        )?],
        None => missing(Config::load_listed(&path), &path, invocation)?,
    };
    if cfgs.is_empty() {
        return Err(Error::new("MissingProfile"));
    }
    let mut offered = std::collections::BTreeMap::new();
    for cfg in &cfgs {
        let names = cfg.profile.servers();
        for (name, server) in &cfg.profile.mcp_servers {
            if names.contains(&&**name) {
                offered.entry(name).or_insert((cfg, server));
            }
        }
    }
    let wanted = invocation.values.first().copied();
    if let Some(name) = wanted
        && !offered.keys().any(|key| &***key == name)
    {
        let names = offered.keys().map(|name| name.to_string());
        let names = Fact::Detail("servers", names.collect::<Vec<_>>().join(", "));
        let server = Fact::Detail("server", name.into());
        return Err(Error::new("UnknownServer").with(server).with(names));
    }
    let servers: Vec<_> = offered
        .into_iter()
        .filter(|(name, _)| wanted.is_none_or(|wanted| wanted == &***name))
        .collect();
    let json_mode = invocation.has("json");
    let _signals = Signals::install()?;
    let clock = Clock::from_env();
    for (name, (cfg, server)) in servers {
        let running = Servers::configured(clock.clone(), cfg);
        let launch = match &server.transport {
            lh_config::layer::McpTransport::Stdio(command) => Some(Launch {
                program: command.program(),
                args: command.args(),
                environment: cfg.variables.as_slice().to_vec(),

                directory: cfg.path.parent(),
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
            .map_or(lh_config::settings::MCP_TIMEOUT_S, |own| own.get());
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
            if json_mode {
                output::json(out, &json!({"server": &**name, "dropped": tools.dropped}))?;
            } else {
                let (word, verb) = match tools.dropped {
                    1 => ("tool", "was"),
                    _ => ("tools", "were"),
                };
                let left = format!("{} more {word} {verb} too large to keep", tools.dropped);
                output::text(out, &format!("{} · {left}\n", &**name))?;
            }
        }
        for tool in tools.tools.iter() {
            let mut states = Vec::with_capacity(cfgs.len());
            for cfg in &cfgs {
                let text = format!("{} {}", &**name, tool.name);
                let state = match cfg.profile.shows(name, &tool.name) {
                    false => "hidden".to_owned(),
                    true => match Rules::verdict(cfg.profile.policy.rules("mcp").decide(&text)) {
                        Verdict::Program(_) => "program".to_owned(),
                        verdict => verdict.to_string(),
                    },
                };
                states.push((cfg.name.as_str(), state));
            }

            if json_mode {
                let mut profiles = Map::new();
                for (profile, state) in states {
                    profiles.insert(profile.to_owned(), Value::String(state));
                }
                output::json(
                    out,
                    &json!({
                        "server": &**name,
                        "tool": &tool.name,
                        "profiles": Value::Object(profiles),
                    }),
                )?;
            } else {
                let states = states
                    .into_iter()
                    .map(|(profile, state)| format!("{profile} {state}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                output::text(out, &format!("{} {} · {states}\n", &**name, tool.name))?;
            }
        }
    }
    out.flush()?;
    Ok(0)
}
#[cfg(test)]
mod tests {
    use super::*;
    use lh_testkit::{profile, tempdir, write};
    use serde_json::json;

    #[test]
    fn login_and_logout_have_one_profile_scoped_server_argument() {
        for action in ["login", "logout"] {
            let argv = [
                "mcp",
                action,
                "--config",
                "synthetic.yaml",
                "--profile",
                "chosen",
                "server",
            ]
            .map(str::to_owned);
            let parsed = super::super::parse(&argv).unwrap();
            assert_eq!(parsed.spec.0, format!("mcp {action}"));
            assert_eq!(parsed.values, ["server"]);
            assert_eq!(parsed.get("profile"), Some("chosen"));
            let missing = ["mcp", action].map(str::to_owned);
            assert!(super::super::parse(&missing).is_err());
        }
    }
    #[test]
    fn an_unoffered_server_is_rejected_before_ui_or_credential_effects() {
        let root = tempdir();
        let path = root.path().join("config.json");
        write(
            &path,
            json!({
                "default": "fixture",
                "servers": {
                    "private": {
                        "url": "https://resource.invalid",
                        "oauth": {"issuer": "https://issuer.invalid", "client_id": "registered"},
                    }
                },
                "profiles": {"fixture": profile("m", "https://provider.invalid")},
            }),
        );
        for action in ["login", "logout"] {
            let argv = vec![
                "mcp".into(),
                action.into(),
                "--config".into(),
                path.to_str().unwrap().into(),
                "private".into(),
            ];
            let invocation = super::super::parse(&argv).unwrap();
            assert_eq!(
                configured(&invocation).err().unwrap().name(),
                "UnknownServer"
            );
        }
    }
}
