//! Opening records and machine policy from the same resolved config as `lh run`.
use lh_core::{
    error::{Error, Result},
    grant::{Edge, Grant, Layer, Tree},
    record::{Frame, Settings},
};
use lh_host::{clock::Clock, config::Config};
use lh_session::{
    machine,
    record::{Header, Record, VERSION},
    retry::Budget,
};

/// Assembles the opening frame and policy without reimplementing prompt or schema assembly.
pub fn configured(config: &Config, clock: &Clock) -> Result<(Vec<Record>, machine::Config)> {
    let shell = config.shell.clone().ok_or(Error::new("MissingShell"))?;
    let (frame, machine) = framed(config);

    let opening = vec![
        Record::Session(Header {
            version: VERSION,
            shell,
            created_ms: clock.wall_ms(),
        }),
        Record::Frame(frame),
        Record::Settings(Settings {
            name: None,
            profile: config.name.clone(),
            effort: config.effort,
            shell: None,
        }),
    ];

    Ok((opening, machine))
}

/// What a profile asks of a session, whenever it is read: the frame its
/// requests carry, and what the machine holds the session to.
pub(crate) fn framed(config: &Config) -> (Frame, machine::Config) {
    let frame = lh_config::settings::frame(config, &[]);
    let mcp = frame.tool("mcp").is_some();
    let agents = frame.tool("agent").is_some();

    let machine = machine::Config {
        grant: root(config),
        command_timeout_s: config.profile.command_timeout_s.0,
        mcp,
        agents,
        view: !config.profile.media.is_empty(),
        retry: Budget {
            elapsed_ms: u64::from(config.profile.retry_budget_s) * 1000,
            ..Budget::default()
        },
        compact_threshold: config
            .profile
            .compact_threshold
            .map(|value| u64::from(value.0)),
        context_tokens: config
            .profile
            .context_tokens
            .map(|value| u64::from(value.0)),
        compaction: config.profile.compaction.clone(),
        compact_prompt: Some(config.prompts.compact.clone()),
        efforts: config.profile.efforts.clone(),
    };

    (frame, machine)
}

/// The profile's own request, with policy-program paths already resolved by config.
pub(crate) fn layer(config: &Config) -> Layer {
    let mut servers = std::collections::BTreeMap::<String, Vec<String>>::new();
    for entry in &config.profile.mcp {
        servers
            .entry(entry.server.to_string())
            .or_default()
            .push(entry.tools.as_str().into());
    }

    Layer {
        profile: config.name.clone(),
        policy: config.profile.policy.clone(),
        servers,
        mounts: config
            .profile
            .mounts
            .iter()
            .filter(|(_, mount)| mount.model == lh_config::layer::ModelAccess::Read)
            .map(|(name, _)| name.clone())
            .collect(),
        agents: config
            .profile
            .agents
            .iter()
            .map(|name| (name.clone(), Edge::Carved))
            .collect(),
    }
}

fn root(config: &Config) -> Grant {
    Grant::root(
        Tree {
            auto: config.auto,
            running: config.profile.max_running_agents.0,
            attended: false,
        },
        layer(config),
    )
}
