//! Portable cache-warming economics and diagnostics. The host supplies time,
//! token counts, and prices; this module never sends a request or edits a frame.
use crate::usage::{Cost, dollars};
use serde::{Deserialize, Serialize};

/// Maximum warming windows, measured by the host from real request activity.
pub const ACTIVE_LIMIT_MS: u64 = 3_600_000;
pub const IDLE_LIMIT_MS: u64 = 1_800_000;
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

/// Compare one cached refresh (plus one output token) with the incremental
/// cost of a future cache miss. Explicit-write providers need a known write
/// price; implicit caches use a positive write price when present, else input.
pub fn evaluate(
    prompt_tokens: u64,
    cost: Option<Cost>,
    phase: Phase,
    explicit_writes: bool,
) -> Decision {
    let mut decision = Decision {
        phase,
        warm_cost: 0.0,
        miss_cost: 0.0,
        continuation_probability: match phase {
            Phase::Streaming => 1.0,
            Phase::Idle => 0.15,
        },
        expected_savings: 0.0,
        economics_available: false,
        action: Action::Stop,
    };
    let Some(cost) = cost else {
        return decision;
    };
    if prompt_tokens == 0 || !cost.valid() {
        return decision;
    }
    let rates = cost.rates(prompt_tokens);
    let Some(read) = rates.cache_read_usd_per_million else {
        return decision;
    };
    let cold = if explicit_writes {
        let Some(write) = rates.cache_write_usd_per_million else {
            return decision;
        };
        write
    } else {
        rates
            .cache_write_usd_per_million
            .filter(|write| *write > 0.0)
            .unwrap_or(rates.input_usd_per_million)
    };
    let output = rates.output_usd_per_million;
    if cold == 0.0 && read == 0.0 && output == 0.0 {
        return decision;
    }
    // Cost::valid bounds every selected rate, so even u64::MAX tokens leave
    // these calculations finite. No unselected long-context rate is reused.
    let millions = prompt_tokens as f64 / 1_000_000.0;
    let hit = millions * read;
    decision.warm_cost = hit + output / 1_000_000.0;
    decision.miss_cost = (millions * cold - hit).max(0.0);
    decision.expected_savings =
        decision.continuation_probability * decision.miss_cost - decision.warm_cost;
    decision.economics_available = true;
    if decision.expected_savings >= MIN_EXPECTED_SAVINGS {
        decision.action = Action::Warm;
    }
    decision
}

/// Refresh at 90% of the lifetime, with at least ten seconds before expiry.
/// Lifetimes too short to leave that margin cannot be scheduled.
pub fn delay_ms(ttl_s: u32) -> Option<u64> {
    let ttl_ms = u64::from(ttl_s) * 1000;
    let latest = ttl_ms.checked_sub(10_000)?;
    (latest > 0).then_some((ttl_ms * 9 / 10).min(latest))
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
    use crate::{json::Int, usage::Above};
    use serde_json::json;

    fn prices() -> Cost {
        Cost {
            input_usd_per_million: 4.0,
            output_usd_per_million: 20.0,
            cache_read_usd_per_million: Some(0.2),
            cache_write_usd_per_million: Some(8.0),
            above: None,
        }
    }

    fn close(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 1e-12, "{actual} != {expected}");
    }

    fn unavailable(decision: Decision) {
        assert!(!decision.economics_available, "{decision:?}");
        assert_eq!(decision.action, Action::Stop);
        assert_eq!(decision.warm_cost, 0.0);
        assert_eq!(decision.miss_cost, 0.0);
        assert_eq!(decision.expected_savings, 0.0);
        assert!(serde_json::to_value(decision).is_ok());
    }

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
        assert_eq!(ACTIVE_LIMIT_MS, 3_600_000);
        assert_eq!(IDLE_LIMIT_MS, 1_800_000);
    }

    #[test]
    fn economics_include_cached_reads_one_output_token_and_phase_probability() {
        for (phase, probability) in [(Phase::Streaming, 1.0), (Phase::Idle, 0.15)] {
            let decision = evaluate(100_000, Some(prices()), phase, true);
            assert_eq!(decision.phase, phase);
            assert!(decision.economics_available);
            close(decision.warm_cost, 0.02002);
            close(decision.miss_cost, 0.78);
            close(decision.continuation_probability, probability);
            close(decision.expected_savings, probability * 0.78 - 0.02002);
            assert_eq!(decision.action, Action::Warm);
        }
    }

    #[test]
    fn minimum_margin_is_inclusive_and_net_of_the_refresh() {
        let mut cost = prices();
        cost.cache_read_usd_per_million = Some(0.0);
        cost.cache_write_usd_per_million = None;
        cost.output_usd_per_million = 0.0;
        for (input, action) in [
            (MIN_EXPECTED_SAVINGS - 0.000001, Action::Stop),
            (MIN_EXPECTED_SAVINGS, Action::Warm),
            (MIN_EXPECTED_SAVINGS + 0.000001, Action::Warm),
        ] {
            cost.input_usd_per_million = input;
            let decision = evaluate(1_000_000, Some(cost), Phase::Streaming, false);
            assert!(decision.economics_available);
            close(decision.expected_savings, input);
            assert_eq!(decision.action, action);
        }
        cost.input_usd_per_million = MIN_EXPECTED_SAVINGS;
        cost.output_usd_per_million = 1.0;
        assert_eq!(
            evaluate(1_000_000, Some(cost), Phase::Streaming, false).action,
            Action::Stop
        );
    }

    #[test]
    fn idle_probability_can_stop_a_streaming_winner() {
        let mut cost = prices();
        cost.cache_write_usd_per_million = None;
        let streaming = evaluate(100_000, Some(cost), Phase::Streaming, false);
        let idle = evaluate(100_000, Some(cost), Phase::Idle, false);
        assert_eq!(streaming.action, Action::Warm);
        assert_eq!(idle.action, Action::Stop);
        close(idle.expected_savings, 0.15 * 0.38 - 0.02002);
    }

    #[test]
    fn implicit_caches_use_positive_writes_or_base_input_but_explicit_never_guesses() {
        let mut cost = prices();
        let with_write = evaluate(100_000, Some(cost), Phase::Streaming, false);
        close(with_write.miss_cost, 0.78);
        for write in [None, Some(0.0)] {
            cost.cache_write_usd_per_million = write;
            let implicit = evaluate(100_000, Some(cost), Phase::Streaming, false);
            assert!(implicit.economics_available);
            close(implicit.miss_cost, 0.38);
        }
        // A known zero explicit write remains zero, not the base input rate.
        let explicit = evaluate(100_000, Some(cost), Phase::Streaming, true);
        assert!(explicit.economics_available);
        assert_eq!(explicit.miss_cost, 0.0);
        assert_eq!(explicit.action, Action::Stop);
        cost.cache_write_usd_per_million = None;
        unavailable(evaluate(100_000, Some(cost), Phase::Streaming, true));
    }

    #[test]
    fn no_tokens_no_price_missing_reads_and_all_zero_rates_are_unavailable() {
        unavailable(evaluate(0, Some(prices()), Phase::Streaming, false));
        unavailable(evaluate(100_000, None, Phase::Idle, false));
        let mut cost = prices();
        cost.cache_read_usd_per_million = None;
        unavailable(evaluate(100_000, Some(cost), Phase::Streaming, false));
        cost.input_usd_per_million = 0.0;
        cost.output_usd_per_million = 0.0;
        cost.cache_read_usd_per_million = Some(0.0);
        for write in [None, Some(0.0)] {
            cost.cache_write_usd_per_million = write;
            for explicit in [false, true] {
                unavailable(evaluate(100_000, Some(cost), Phase::Streaming, explicit));
            }
        }
    }

    #[test]
    fn invalid_prices_never_produce_nan_or_warm() {
        for bad in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -1.0,
            1_000_001.0,
        ] {
            for field in 0..4 {
                let mut cost = prices();
                match field {
                    0 => cost.input_usd_per_million = bad,
                    1 => cost.output_usd_per_million = bad,
                    2 => cost.cache_read_usd_per_million = Some(bad),
                    3 => cost.cache_write_usd_per_million = Some(bad),
                    _ => unreachable!(),
                }
                unavailable(evaluate(u64::MAX, Some(cost), Phase::Streaming, false));
            }
        }
    }

    #[test]
    fn malformed_long_context_tiers_are_unavailable() {
        let mut cost = prices();
        cost.above = Some(Above {
            tokens: Int(0),
            input_usd_per_million: 8.0,
            output_usd_per_million: 40.0,
            cache_read_usd_per_million: Some(0.4),
            cache_write_usd_per_million: Some(16.0),
        });
        unavailable(evaluate(100_000, Some(cost), Phase::Streaming, true));
        cost.above.as_mut().unwrap().tokens = Int(10);
        cost.above.as_mut().unwrap().cache_read_usd_per_million = Some(f64::NAN);
        unavailable(evaluate(100_000, Some(cost), Phase::Streaming, true));
    }

    #[test]
    fn zero_cached_read_is_known_and_large_counts_remain_finite() {
        let mut cost = prices();
        cost.cache_read_usd_per_million = Some(0.0);
        let decision = evaluate(u64::MAX, Some(cost), Phase::Streaming, true);
        assert!(decision.economics_available);
        assert!(decision.warm_cost.is_finite());
        assert!(decision.miss_cost.is_finite());
        assert!(decision.expected_savings.is_finite());
        assert_eq!(decision.action, Action::Warm);
    }

    #[test]
    fn more_expensive_hits_have_no_negative_miss_or_positive_savings() {
        let mut cost = prices();
        cost.cache_read_usd_per_million = Some(10.0);
        let decision = evaluate(100_000, Some(cost), Phase::Streaming, true);
        assert!(decision.economics_available);
        assert_eq!(decision.miss_cost, 0.0);
        assert!(decision.expected_savings < 0.0);
        assert_eq!(decision.action, Action::Stop);
    }

    #[test]
    fn long_context_selects_all_rates_at_the_strict_boundary_without_fallback() {
        let mut cost = prices();
        cost.above = Some(Above {
            tokens: Int(100_000),
            input_usd_per_million: 10.0,
            output_usd_per_million: 40.0,
            cache_read_usd_per_million: Some(0.5),
            cache_write_usd_per_million: Some(20.0),
        });
        let base = evaluate(100_000, Some(cost), Phase::Streaming, true);
        close(base.warm_cost, 0.02002);
        close(base.miss_cost, 0.78);
        let high = evaluate(100_001, Some(cost), Phase::Streaming, true);
        close(high.warm_cost, 0.0500405);
        close(high.miss_cost, 1.9500195);
        cost.above.as_mut().unwrap().cache_write_usd_per_million = None;
        unavailable(evaluate(100_001, Some(cost), Phase::Streaming, true));
        let implicit = evaluate(100_001, Some(cost), Phase::Streaming, false);
        close(implicit.miss_cost, 0.9500095);
        cost.above.as_mut().unwrap().cache_read_usd_per_million = None;
        unavailable(evaluate(100_001, Some(cost), Phase::Streaming, false));
        assert!(evaluate(100_000, Some(cost), Phase::Streaming, true).economics_available);
    }

    #[test]
    fn refresh_delay_leaves_the_required_margin_without_overflow() {
        for ttl in [0, 1, 9, 10] {
            assert_eq!(delay_ms(ttl), None);
        }
        for (ttl, delay) in [
            (11, 1000),
            (15, 5000),
            (99, 89_000),
            (100, 90_000),
            (101, 90_900),
            (300, 270_000),
            (3600, 3_240_000),
            (86400, 77_760_000),
        ] {
            assert_eq!(delay_ms(ttl), Some(delay));
        }
        let ttl_ms = u64::from(u32::MAX) * 1000;
        assert_eq!(delay_ms(u32::MAX), Some(ttl_ms * 9 / 10));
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

    #[test]
    fn status_text_owns_due_seconds_economics_and_a_single_line_reason() {
        let mut status = Status {
            state: State::Scheduled,
            reason: Some("cache ready\n next\trefresh".into()),
            next_at_ms: Some(2001),
            decision: Some(evaluate(100_000, Some(prices()), Phase::Idle, true)),
        };
        let text = status.text(1000);
        for part in [
            "cache warming: scheduled",
            "due in 2s",
            "idle · warm · p=0.15",
            "expected savings=$0.10",
            "miss=$0.78",
            "min margin=$0.05",
            "cache ready next refresh",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(text.contains(&format!("refresh={}", dollars(0.02002))));
        assert_eq!(text.lines().count(), 1);
        assert!(status.text(2000).contains("due in 1s"));
        assert!(status.text(2001).contains("due in 0s"));
        assert!(status.text(u64::MAX).contains("due in 0s"));
        status.next_at_ms = Some(u64::MAX);
        assert!(status.text(0).contains("due in 18446744073709552s"));
        status.state = State::Refreshing;
        status.next_at_ms = None;
        assert!(status.text(0).starts_with("cache warming: refreshing"));
        assert!(!status.text(0).contains("due in"));
    }

    #[test]
    fn unavailable_and_negative_status_economics_are_not_shown_as_free_savings() {
        let mut status = Status {
            state: State::Inactive,
            reason: None,
            next_at_ms: None,
            decision: Some(evaluate(100_000, None, Phase::Streaming, false)),
        };
        let text = status.text(0);
        assert!(text.contains("streaming · stop · p=1.00"));
        assert!(text.contains("economics unavailable"));
        assert!(text.contains("expected savings=unknown"));
        assert!(text.contains("refresh=unknown · miss=unknown"));
        assert!(text.contains("min margin=$0.05"));
        let mut cost = prices();
        cost.cache_read_usd_per_million = Some(10.0);
        status.decision = Some(evaluate(100_000, Some(cost), Phase::Streaming, true));
        assert!(status.text(0).contains("expected savings=-$"));
    }

    #[test]
    fn status_round_trips_as_public_data_with_native_enum_names() {
        let status = Status {
            state: State::Refreshing,
            reason: Some("refresh due".into()),
            next_at_ms: Some(10_000),
            decision: Some(evaluate(100_000, Some(prices()), Phase::Idle, true)),
        };
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["state"], "refreshing");
        assert_eq!(value["decision"]["phase"], "idle");
        assert_eq!(value["decision"]["action"], "warm");
        assert_eq!(serde_json::from_value::<Status>(value).unwrap(), status);
        let value = serde_json::to_value(Status::default()).unwrap();
        assert_eq!(
            serde_json::from_value::<Status>(value).unwrap(),
            Status::default()
        );
    }
}
