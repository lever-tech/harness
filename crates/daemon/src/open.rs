//! Opening records and machine policy from the same resolved config as `lh run`.
use lh_core::{
    error::{Error, Result},
    record::Settings,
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
    let mut frame = lh_config::settings::frame(config, &[]);
    frame.tools = lh_core::conversation::placed(&frame.tools, &shell);
    let mcp = frame.tool("mcp").is_some();
    let agents = frame.tool("agent").is_some();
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
    let machine = machine::Config {
        profile: config.name.clone(),
        auto: config.auto,
        approver: false,
        policy: config.file.policy.clone(),
        command_timeout_s: config.file.command_timeout_s.0,
        mcp,
        agents,
        view: !config.profile.media.is_empty(),
        retry: Budget {
            elapsed_ms: u64::from(config.file.retry_budget_s) * 1000,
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
    };
    Ok((opening, machine))
}
