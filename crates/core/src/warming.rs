//! Portable cache-warming economics and diagnostics. The host supplies time,
//! token counts, and prices; this module never sends a request or edits a frame.
use crate::usage::dollars;
use serde::{Deserialize, Serialize};

/// Minimum expected savings in USD after paying for a refresh.
pub const MIN_EXPECTED_SAVINGS: f64 = 0.05;

/// File-wide policy. Idle includes streaming; off never schedules a refresh.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Off,
    #[default]
    Streaming,
    Idle,
}
impl Mode {
    pub const ALL: [Self; 3] = [Self::Off, Self::Streaming, Self::Idle];
}

/// Whether a real turn is still active or is waiting for another user request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Streaming,
    Idle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Warm,
    Stop,
}

/// One refresh's economics, in USD. Unknown economics carry finite zero
/// amounts and `Stop`, never prices guessed from an unavailable cache rate.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Decision {
    pub phase: Phase,
    pub warm_cost: f64,
    pub miss_cost: f64,
    pub continuation_probability: f64,
    pub expected_savings: f64,
    pub economics_available: bool,
    pub action: Action,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    #[default]
    Inactive,
    Scheduled,
    Refreshing,
}

/// Public diagnostics only: no credential, body, endpoint, or filesystem data.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    pub state: State,
    pub reason: Option<String>,
    pub next_at_ms: Option<u64>,
    pub decision: Option<Decision>,
}
impl Default for Status {
    fn default() -> Self {
        Self::inactive("waiting for first request")
    }
}
impl Status {
    pub fn inactive(reason: impl Into<String>) -> Self {
        Self {
            state: State::Inactive,
            reason: Some(reason.into()),
            next_at_ms: None,
            decision: None,
        }
    }

    /// One diagnostic line, using only the caller's clock. Due seconds round
    /// up, never underflow, and a reason's whitespace cannot add another line.
    pub fn text(&self, now_ms: u64) -> String {
        let state = match self.state {
            State::Inactive => "inactive",
            State::Scheduled => "scheduled",
            State::Refreshing => "refreshing",
        };
        let mut out = format!("cache warming: {state}");
        if let Some(next) = self.next_at_ms {
            let seconds = next.saturating_sub(now_ms).div_ceil(1000);
            out.push_str(&format!(" · due in {seconds}s"));
        }
        if let Some(decision) = &self.decision {
            let phase = match decision.phase {
                Phase::Streaming => "streaming",
                Phase::Idle => "idle",
            };
            let action = match decision.action {
                Action::Warm => "warm",
                Action::Stop => "stop",
            };
            out.push_str(&format!(
                " · {phase} · {action} · p={:.2}",
                decision.continuation_probability
            ));
            if decision.economics_available {
                let sign = if decision.expected_savings < 0.0 {
                    "-"
                } else {
                    ""
                };
                out.push_str(&format!(
                    " · expected savings={sign}{} · refresh={} · miss={}",
                    dollars(decision.expected_savings.abs()),
                    dollars(decision.warm_cost),
                    dollars(decision.miss_cost)
                ));
            } else {
                out.push_str(
                    " · economics unavailable · expected savings=unknown · refresh=unknown · miss=unknown",
                );
            }
            out.push_str(&format!(" · min margin={}", dollars(MIN_EXPECTED_SAVINGS)));
        }
        if let Some(reason) = &self.reason {
            let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
            if !reason.is_empty() {
                out.push_str(" · ");
                out.push_str(&reason);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn modes_default_to_streaming_and_serialize_as_native_config_names() {
        assert_eq!(Mode::default(), Mode::Streaming);
        for (mode, name) in Mode::ALL.into_iter().zip(["off", "streaming", "idle"]) {
            assert_eq!(serde_json::to_value(mode).unwrap(), json!(name));
            assert_eq!(serde_json::from_value::<Mode>(json!(name)).unwrap(), mode);
        }
        for invalid in [json!("Streaming"), json!("on"), json!(false), json!(null)] {
            assert!(serde_json::from_value::<Mode>(invalid).is_err());
        }
    }

    #[test]
    fn default_status_waits_for_first_request_and_inactive_clears_diagnostics() {
        let status = Status::default();
        assert_eq!(status.state, State::Inactive);
        assert_eq!(status.reason.as_deref(), Some("waiting for first request"));
        assert_eq!(status.next_at_ms, None);
        assert_eq!(status.decision, None);
        assert_eq!(
            status.text(0),
            "cache warming: inactive · waiting for first request"
        );
        assert_eq!(
            Status::inactive("disabled").text(u64::MAX),
            "cache warming: inactive · disabled"
        );
    }
}
