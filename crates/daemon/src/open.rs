//! Opening records and machine policy from the same resolved config as `lh run`.
use lh_core::{
    argv::Shell,
    grant::{Grant, Layer, Tree},
    record::{Frame, Settings},
};
use lh_host::{clock::Clock, config::Config};
use lh_session::{
    machine,
    record::{Header, Record, VERSION},
    retry::Budget,
};
use std::{collections::BTreeMap, path::PathBuf};

/// Assembles the opening frame and policy without reimplementing prompt or
/// schema assembly. `shells` are the profile's, each resolved in `directory`.
pub fn configured(
    config: &Config,
    (shells, directory): (Vec<Shell>, PathBuf),
    id: &str,
    clock: &Clock,
) -> (Vec<Record>, machine::Config) {
    let (frame, machine) = framed(config, id);

    let opening = vec![
        Record::Session(Header {
            version: VERSION,
            shells,
            directory,
            created_ms: clock.wall(),
        }),
        Record::Frame(frame),
        Record::Settings(Settings {
            name: None,
            profile: config.name.clone(),
            effort: config.effort(),
            shells: None,
            off: BTreeMap::new(),
            agent_descriptions: config.profile.agent_descriptions.clone(),
            model: None,
            agent_model: None,
            agent_effort: None,
            agent_max: None,
        }),
    ];

    (opening, machine)
}

/// What a profile asks of the session `id`, whenever it is read: the frame
/// its requests carry, and what the machine holds the session to.
pub(crate) fn framed(config: &Config, id: &str) -> (Frame, machine::Config) {
    let frame = lh_config::settings::frame(config, &[]);
    let limits = |shell: &lh_config::layer::ShellSpec| machine::ShellLimits {
        name: shell.name.clone(),
        timeout: shell.timeout_s.get().into(),
        max_timeout: shell.max_timeout_s.get().into(),
        output_bytes: shell.output_bytes.get() as usize,
        moves: lh_host::config::moves(shell),
    };
    let machine = machine::Config {
        grant: root(config),
        shells: (config.profile.shells.iter()).map(limits).collect(),
        view: !config.profile.media.is_empty(),
        retry: Budget {
            elapsed_ms: u64::from(config.profile.retry_budget_s.get()) * 1000,
            seed: seed(id),
            ..Budget::default()
        },
        compact_threshold: config
            .profile
            .compact_threshold
            .map(|value| u64::from(value.get())),
        context_tokens: config
            .profile
            .context_tokens
            .map(|value| u64::from(value.get())),
        compaction: config.profile.compaction.clone(),
        compact_prompt: Some(config.prompts.compact.clone()),
        billing: config.profile.billing,
        efforts: config.profile.efforts.clone(),
        default_effort: config.profile.effort,
        model_name: config.model_name.clone(),
        max_running_agents: Some(config.profile.max_running_agents.get()),
    };

    (frame, machine)
}

/// The spread of the session `id`'s retries: a seed of its own, the same on
/// every start, and never zero, which would spread nothing.
fn seed(id: &str) -> u64 {
    // FNV-1a over the id's bytes: short ids still mix every bit.
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut hash = OFFSET;
    for byte in id.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }

    hash.max(1)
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
            .filter(|(_, mount)| !mount.private)
            .map(|(name, _)| name.clone())
            .collect(),
        agents: config.profile.agents.iter().cloned().collect(),
        agent_targets: config.profile.agent_targets.clone(),
    }
}

fn root(config: &Config) -> Grant {
    Grant::root(
        Tree {
            auto: config.auto,
            running: config.profile.max_running_agents.get(),
            attended: false,
        },
        layer(config),
    )
}

#[cfg(test)]
mod tests {
    use super::seed;

    #[test]
    fn each_session_seeds_a_retry_spread_of_its_own() {
        let root = seed("root");
        let child = seed("root/review");

        assert_ne!(root, 0);
        assert_ne!(child, 0);
        assert_ne!(root, child);
        // A session that starts again waits as it did: the seed is its id's.
        assert_eq!(root, seed("root"));
    }
}
