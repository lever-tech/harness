//! Allowlisted local provenance. These records never enter a provider request.
use crate::{
    config::{Config, Int},
    conversation, text,
    usage::Cost,
};
use serde::{Deserialize, Serialize};

/// Build-time facts, not the current checkout or the task repository.
/// A dirty revision identifies a base commit, not the uncommitted changes.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Build {
    pub version: String,
    pub revision: Option<String>,
    pub dirty: Option<bool>,
}
impl Build {
    fn current() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").into(),
            revision: option_env!("LH_BUILD_REVISION").map(str::to_owned),
            dirty: option_env!("LH_BUILD_DIRTY").map(|value| value == "true"),
        }
    }
    fn valid(&self) -> bool {
        text::valid(&self.version, 64)
            && self.revision.as_deref().is_none_or(|revision| {
                matches!(revision.len(), 40 | 64)
                    && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
            && (self.dirty.is_none() || self.revision.is_some())
    }
}

/// The immediate parent turn and call that sent this child's prompt.
/// The session tree identifies the parent; no paths are copied into tracing.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub turn: u64,
    pub tool_call_id: String,
    /// End of the parent policy record. Disambiguates call IDs reused
    /// after an edit within the same turn, without new parent events.
    pub parent_bytes: u64,
}

/// Once per traced turn, including resumes. This metadata never affects
/// replay, messages, usage, frames, or provider requests.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Trace {
    pub build: Build,
    /// None when this run cannot price the model retained by the frame.
    pub cost: Option<Cost>,
    pub retry_max: Int<0, 16>,
    pub idle_timeout_s: Int<1, 600>,
    pub command_timeout_s: Int<1, { conversation::TIMEOUT_LIMIT }>,
    pub command_output_bytes: Int<1024, 1_048_576>,
    pub max_running_agents: Int<1, 64>,
    pub compact_threshold: Option<Int<1, 1_000_000_000>>,
    pub origin: Option<Origin>,
}
impl Trace {
    pub(crate) fn turn(cfg: &Config, cost: Option<Cost>, origin: Option<Origin>) -> Self {
        Self {
            build: Build::current(),
            cost,
            retry_max: cfg.file.retry_max,
            idle_timeout_s: cfg.file.idle_timeout_s,
            command_timeout_s: cfg.file.command_timeout_s,
            command_output_bytes: cfg.profile.command_output_bytes,
            max_running_agents: cfg.profile.max_running_agents,
            compact_threshold: cfg.profile.compact_threshold,
            origin,
        }
    }
    /// Validate canonical trace metadata, as session readers and writers do.
    pub fn valid(&self) -> bool {
        // Check constructed values too: Int rejects external bad values at
        // parse time, but its tuple constructor is available inside lh.
        self.build.valid()
            && self.cost.is_none_or(|cost| cost.valid())
            && self.retry_max.valid()
            && self.idle_timeout_s.valid()
            && self.command_timeout_s.valid()
            && self.command_output_bytes.valid()
            && self.max_running_agents.valid()
            && self.compact_threshold.is_none_or(Int::valid)
            && self.origin.as_ref().is_none_or(|origin| {
                origin.turn > 0 && origin.parent_bytes > 0 && text::valid(&origin.tool_call_id, 256)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{session::Record, turn::Outcome};
    /// Explicit local measurement, never a timing-sensitive pass/fail test.
    #[test]
    #[ignore = "run mk measure-tracing to measure capture and encoding overhead"]
    fn capture_overhead() {
        let tmp = crate::test_support::tempdir();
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
            let trace = Trace::turn(std::hint::black_box(&cfg), cfg.profile.cost, None);
            assert!(trace.valid());
            let record = super::super::Record::Trace(trace);
            bytes += std::hint::black_box(crate::json::encode(&record, 4095).unwrap()).len() + 1;
        }
        println!(
            "tracing capture+validation+encoding: {:.3} us/turn, {} bytes/turn; {} turns; excludes existing log I/O",
            started.elapsed().as_secs_f64() * 1e6 / count as f64,
            bytes / count,
            count
        );
    }

    #[test]
    fn maximum_metadata_fits_the_per_turn_budget() {
        let rate = 1.234_567_890_123_456_7e-123;
        let trace: Trace = serde_json::from_value(serde_json::json!({
            "build":{"version":"\u{0001}".repeat(64),"revision":"a".repeat(64),"dirty":true},
            "cost":{"input_usd_per_million":rate,"output_usd_per_million":rate,
                "cache_read_usd_per_million":rate,"cache_write_usd_per_million":rate,
                "above":{"tokens":1000000000,"input_usd_per_million":rate,
                    "output_usd_per_million":rate,"cache_read_usd_per_million":rate,
                    "cache_write_usd_per_million":rate}},
            "retry_max":16,"idle_timeout_s":600,"command_timeout_s":conversation::TIMEOUT_LIMIT,
            "command_output_bytes":1048576,"max_running_agents":64,"compact_threshold":1000000000,
            "origin":{"turn":u64::MAX,"tool_call_id":"\u{0001}".repeat(256),"parent_bytes":u64::MAX}
        }))
        .unwrap();
        assert!(trace.valid());
        let trace_bytes = serde_json::to_vec(&Record::Trace(trace)).unwrap().len() + 1;
        let mut done = Record::done(&Ok(Outcome::Completed), u64::MAX);
        let legacy_bytes = serde_json::to_vec(&done).unwrap().len();
        if let Record::Done { at_ms, .. } = &mut done {
            *at_ms = Some(u64::MAX);
        }
        let completion_bytes = serde_json::to_vec(&done).unwrap().len() - legacy_bytes;
        assert!(completion_bytes > 0);
        assert!(
            trace_bytes + completion_bytes < 4096,
            "{trace_bytes} trace bytes plus {completion_bytes} completion bytes"
        );
    }

    #[test]
    fn unknown_builds_are_honest_and_origins_and_rates_are_validated() {
        let build = Build {
            version: "fixture".into(),
            revision: None,
            dirty: None,
        };
        assert!(build.valid());
        assert!(
            !Build {
                dirty: Some(false),
                ..build.clone()
            }
            .valid()
        );
        assert!(
            !Build {
                revision: Some("synthetic-secret".into()),
                ..build.clone()
            }
            .valid()
        );
        assert!(
            Build {
                revision: Some("a".repeat(40)),
                dirty: Some(true),
                ..build
            }
            .valid()
        );
        let mut trace: Trace = serde_json::from_value(serde_json::json!({
            "build":{"version":"fixture","revision":null,"dirty":null},
            "cost":null,"retry_max":0,"idle_timeout_s":1,"command_timeout_s":1,
            "command_output_bytes":1024,"max_running_agents":1,"compact_threshold":null,
            "origin":{"turn":1,"tool_call_id":"call","parent_bytes":100}
        }))
        .unwrap();
        assert!(trace.valid());
        trace.origin.as_mut().unwrap().turn = 0;
        assert!(!trace.valid());
        trace.origin.as_mut().unwrap().turn = 1;
        trace.origin.as_mut().unwrap().parent_bytes = 0;
        assert!(!trace.valid());
        trace.origin = None;
        trace.cost = Some(Cost {
            input_usd_per_million: -1.0,
            output_usd_per_million: 0.0,
            cache_read_usd_per_million: None,
            cache_write_usd_per_million: None,
            above: None,
        });
        assert!(!trace.valid());
    }
}
