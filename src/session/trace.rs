//! Allowlisted local provenance. The record is the portable core's; the host
//! knows its own build and the config a turn runs with.
use crate::config::Config;
use lh_core::usage::Cost;

pub use lh_core::trace::{Build, Origin, Trace};

/// This build's own version, not the core's.
fn current() -> Build {
    Build {
        version: env!("CARGO_PKG_VERSION").into(),
        revision: option_env!("LH_BUILD_REVISION").map(str::to_owned),
        dirty: option_env!("LH_BUILD_DIRTY").map(|value| value == "true"),
    }
}

/// The trace a turn writes, from the config it runs.
pub(crate) fn turn(cfg: &Config, cost: Option<Cost>, origin: Option<Origin>) -> Trace {
    Trace {
        build: current(),
        cost,
        retry_max: lh_core::json::Int(cfg.file.retry_max),
        idle_timeout_s: lh_core::json::Int(lh_config::settings::IDLE_TIMEOUT_S),
        command_timeout_s: cfg.file.command_timeout_s,
        command_output_bytes: cfg.profile.command_output_bytes,
        max_running_agents: cfg.profile.max_running_agents,
        compact_threshold: cfg.profile.compact_threshold,
        origin,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Explicit local measurement, never a timing-sensitive pass/fail test.
    #[test]
    #[ignore = "run mk measure-tracing to measure capture and encoding overhead"]
    fn capture_overhead() {
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("config.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "default":"fixture", "tracing":true,
                "profiles":{"fixture":{"endpoint":"http://127.0.0.1:1/model","model":"fixture",
                    "cost":{"input_usd_per_million":1.0,"output_usd_per_million":2.0}}}
            })
            .to_string(),
        )
        .unwrap();
        let cfg = Config::load(&path, None).unwrap();
        let count: usize = 10_000;
        let started = std::time::Instant::now();
        let mut bytes = 0;
        for _ in 0..count {
            let trace = turn(std::hint::black_box(&cfg), cfg.profile.cost, None);
            assert!(trace.valid());
            let record = super::super::Record::Trace(trace);
            bytes += std::hint::black_box(lh_core::json::encode(&record, 4095).unwrap()).len() + 1;
        }
        println!(
            "tracing capture+validation+encoding: {:.3} us/turn, {} bytes/turn; {} turns; excludes existing log I/O",
            started.elapsed().as_secs_f64() * 1e6 / count as f64,
            bytes / count,
            count
        );
    }
}
