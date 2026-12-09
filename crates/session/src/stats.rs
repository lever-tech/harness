//! Pure, portable usage, cost, cache, latency, and speed analytics over session logs.
//!
//! Feeds CLI (`lh stats`), `lh serve` (`GET /api/stats`), and TUI (`/stats`)
//! from one shared aggregation core without duplicating math or I/O.
use crate::record::Record;
use lh_core::{
    conversation::{Role, Status},
    record::Purpose,
    url::Url,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const MS_PER_HOUR: u64 = 3_600_000;
const MS_PER_DAY: u64 = 86_400_000;

/// How grouped breakdown rows are bucketed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupBy {
    #[default]
    Model,
    Provider,
    Profile,
    Day,
    Week,
    Month,
}

impl GroupBy {
    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "model" => Ok(Self::Model),
            "provider" => Ok(Self::Provider),
            "profile" => Ok(Self::Profile),
            "day" => Ok(Self::Day),
            "week" => Ok(Self::Week),
            "month" => Ok(Self::Month),
            other => Err(format!(
                "unknown group_by {other:?}; expected model, provider, profile, day, week, or month"
            )),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Provider => "provider",
            Self::Profile => "profile",
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
        }
    }
}

/// Filter applied while aggregating session logs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct StatsFilter {
    pub since_ms: Option<u64>,
    pub until_ms: Option<u64>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub profile: Option<String>,
    pub purpose: Option<Purpose>,
    pub group_by: GroupBy,
}

/// One normalized request attempt, suitable for `--jsonl` export or aggregation.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AttemptRow {
    pub session_id: String,
    pub timestamp_ms: u64,
    pub profile: String,
    pub model: String,
    pub provider: String,
    pub wire: String,
    pub purpose: Purpose,
    pub attempt: u32,
    pub http_status: u16,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer_ttft_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encode_tok_s: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decode_tok_s: Option<f64>,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_write_1h_tokens: u64,
    pub completion_tokens: u64,
    pub reasoning_tokens: u64,
    pub cost_usd: f64,
    pub cold_usd: f64,
    pub priced: bool,
}

/// Aggregated metrics for either the overall summary or one grouped bucket.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct StatsBucket {
    pub key: String,
    pub sessions: u64,
    pub requests: u64,
    pub ok_requests: u64,
    pub failed_requests: u64,
    pub retried_requests: u64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_write_1h_tokens: u64,
    pub completion_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub cache_hit_pct: f64,
    pub cost_usd: f64,
    pub cache_saved_usd: f64,
    pub cost_share_pct: f64,
    pub token_share_pct: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_p50_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_p95_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_avg_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer_ttft_p50_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg_encode_tok_s: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg_decode_tok_s: Option<f64>,
    pub tool_calls: u64,
    pub tool_failures: u64,
}

/// Complete analytics report shared across CLI, Web, and TUI.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StatsReport {
    pub group_by: GroupBy,
    pub sessions_scanned: u64,
    pub summary: StatsBucket,
    pub buckets: Vec<StatsBucket>,
}

#[derive(Default)]
struct Accumulator {
    sessions: BTreeSet<String>,
    requests: u64,
    ok_requests: u64,
    failed_requests: u64,
    retried_requests: u64,
    prompt_tokens: u64,
    cached_tokens: u64,
    cache_write_tokens: u64,
    cache_write_1h_tokens: u64,
    completion_tokens: u64,
    reasoning_tokens: u64,
    cost_usd: f64,
    cache_saved_usd: f64,
    ttft_ms: Vec<u64>,
    answer_ttft_ms: Vec<u64>,
    encode_tokens: u64,
    encode_ms: u64,
    decode_tokens: u64,
    decode_ms: u64,
    tool_calls: u64,
    tool_failures: u64,
}

impl Accumulator {
    fn add_attempt(
        &mut self,
        row: &AttemptRow,
        encode_rate: Option<(u64, u64)>,
        decode_rate: Option<(u64, u64)>,
    ) {
        self.sessions.insert(row.session_id.clone());
        self.requests += 1;
        if row.ok {
            self.ok_requests += 1;
        } else {
            self.failed_requests += 1;
        }
        if row.attempt > 1 {
            self.retried_requests += 1;
        }
        self.prompt_tokens = self.prompt_tokens.saturating_add(row.prompt_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(row.cached_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(row.cache_write_tokens);
        self.cache_write_1h_tokens = self
            .cache_write_1h_tokens
            .saturating_add(row.cache_write_1h_tokens);
        self.completion_tokens = self.completion_tokens.saturating_add(row.completion_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(row.reasoning_tokens);
        if row.priced {
            self.cost_usd += row.cost_usd;
            if row.cold_usd > row.cost_usd {
                self.cache_saved_usd += row.cold_usd - row.cost_usd;
            }
        }
        if let Some(ms) = row.ttft_ms {
            self.ttft_ms.push(ms);
        }
        if let Some(ms) = row.answer_ttft_ms {
            self.answer_ttft_ms.push(ms);
        }
        if let Some((tokens, ms)) = encode_rate
            && tokens > 0
            && ms > 0
        {
            self.encode_tokens = self.encode_tokens.saturating_add(tokens);
            self.encode_ms = self.encode_ms.saturating_add(ms);
        }
        if let Some((tokens, ms)) = decode_rate
            && tokens > 0
            && ms > 0
        {
            self.decode_tokens = self.decode_tokens.saturating_add(tokens);
            self.decode_ms = self.decode_ms.saturating_add(ms);
        }
    }

    fn add_tool(&mut self, failed: bool) {
        self.tool_calls += 1;
        if failed {
            self.tool_failures += 1;
        }
    }

    fn finish(mut self, key: String, total_cost: f64, total_tokens_all: u64) -> StatsBucket {
        let total_tokens = self.prompt_tokens.saturating_add(self.completion_tokens);
        let cache_hit_pct = if self.prompt_tokens > 0 {
            (self.cached_tokens as f64 / self.prompt_tokens as f64) * 100.0
        } else {
            0.0
        };
        let cost_share_pct = if total_cost > 0.0 {
            (self.cost_usd / total_cost) * 100.0
        } else {
            0.0
        };
        let token_share_pct = if total_tokens_all > 0 {
            (total_tokens as f64 / total_tokens_all as f64) * 100.0
        } else {
            0.0
        };

        self.ttft_ms.sort_unstable();
        self.answer_ttft_ms.sort_unstable();
        let ttft_p50_ms = percentile(&self.ttft_ms, 50);
        let ttft_p95_ms = percentile(&self.ttft_ms, 95);
        let ttft_avg_ms = if self.ttft_ms.is_empty() {
            None
        } else {
            let sum: u128 = self.ttft_ms.iter().map(|&v| u128::from(v)).sum();
            Some((sum / self.ttft_ms.len() as u128) as u64)
        };
        let answer_ttft_p50_ms = percentile(&self.answer_ttft_ms, 50);

        let avg_encode_tok_s = (self.encode_tokens > 0 && self.encode_ms > 0)
            .then(|| (self.encode_tokens as f64 * 1000.0) / self.encode_ms as f64);
        let avg_decode_tok_s = (self.decode_tokens > 0 && self.decode_ms > 0)
            .then(|| (self.decode_tokens as f64 * 1000.0) / self.decode_ms as f64);

        StatsBucket {
            key,
            sessions: self.sessions.len() as u64,
            requests: self.requests,
            ok_requests: self.ok_requests,
            failed_requests: self.failed_requests,
            retried_requests: self.retried_requests,
            prompt_tokens: self.prompt_tokens,
            cached_tokens: self.cached_tokens,
            cache_write_tokens: self.cache_write_tokens,
            cache_write_1h_tokens: self.cache_write_1h_tokens,
            completion_tokens: self.completion_tokens,
            reasoning_tokens: self.reasoning_tokens,
            total_tokens,
            cache_hit_pct,
            cost_usd: self.cost_usd,
            cache_saved_usd: self.cache_saved_usd,
            cost_share_pct,
            token_share_pct,
            ttft_p50_ms,
            ttft_p95_ms,
            ttft_avg_ms,
            answer_ttft_p50_ms,
            avg_encode_tok_s,
            avg_decode_tok_s,
            tool_calls: self.tool_calls,
            tool_failures: self.tool_failures,
        }
    }
}

/// Streaming per-session cursor that tracks current model/provider/profile
/// while feeding records into `Aggregator`.
pub struct SessionCursor<'a> {
    agg: &'a mut Aggregator,
    session_id: String,
    created_ms: u64,
    last_ms: u64,
    profile: String,
    model: String,
    provider: String,
    wire: String,
}

impl<'a> SessionCursor<'a> {
    pub fn record(&mut self, record: &Record, emit: &mut dyn FnMut(&AttemptRow)) {
        match record {
            Record::Session(header) => {
                self.created_ms = header.created_ms;
                self.last_ms = header.created_ms;
            }
            Record::Frame(frame) => {
                self.model.clone_from(&frame.model);
                self.provider = provider_name(&frame.endpoint);
                self.wire = format!("{:?}", frame.wire).to_ascii_lowercase();
            }
            Record::Settings(settings) => {
                if !settings.profile.is_empty() {
                    self.profile.clone_from(&settings.profile);
                }
            }
            Record::Started { at_ms, .. } => {
                if *at_ms > 0 {
                    self.last_ms = *at_ms;
                }
            }
            Record::Message { message, .. } if message.role == Role::Tool => {
                if let Some(result) = &message.result {
                    let ts = result.started_ms.unwrap_or(self.last_ms);
                    if self
                        .agg
                        .matches_base(ts, &self.model, &self.provider, &self.profile)
                    {
                        let failed = !matches!(result.status, Status::Exited);
                        let key = bucket_key(
                            self.agg.filter.group_by,
                            ts,
                            &self.model,
                            &self.provider,
                            &self.profile,
                        );
                        self.agg.summary.add_tool(failed);
                        self.agg.buckets.entry(key).or_default().add_tool(failed);
                    }
                }
            }
            Record::Attempt(attempt) => {
                let ts = if attempt.ended_unix_ms > 0 {
                    self.last_ms = attempt.ended_unix_ms;
                    attempt.ended_unix_ms
                } else {
                    self.last_ms
                };
                if !self.agg.matches_attempt(
                    ts,
                    &self.model,
                    &self.provider,
                    &self.profile,
                    attempt.purpose,
                ) {
                    return;
                }
                let usage = attempt.usage;
                let prompt_tokens = usage.map_or(0, |u| u.prompt_tokens);
                let cached_tokens = usage.and_then(|u| u.cached_tokens).unwrap_or(0);
                let cache_write_tokens = usage.and_then(|u| u.cache_write_tokens).unwrap_or(0);
                let cache_write_1h_tokens =
                    usage.and_then(|u| u.cache_write_1h_tokens).unwrap_or(0);
                let completion_tokens = usage.map_or(0, |u| u.completion_tokens);
                let reasoning_tokens = usage.and_then(|u| u.reasoning_tokens).unwrap_or(0);
                let (cost_usd, priced) =
                    match usage.and_then(|u| u.cost_usd).or(attempt.cost_usd_estimate) {
                        Some(cost) if cost.is_finite() && cost >= 0.0 => (cost, true),
                        _ => (0.0, false),
                    };
                let cold_usd = attempt
                    .cold_usd_estimate
                    .filter(|c| c.is_finite() && *c >= 0.0)
                    .unwrap_or(0.0);

                let ttft_ms = attempt.output_ms.map(|[first, _]| first);
                let answer_ttft_ms = attempt.answer_ms.map(|[first, _]| first);

                let encode_rate = attempt
                    .timings
                    .and_then(|t| t.encode)
                    .map(|r| (r.tokens, r.ms));
                let decode_rate = attempt
                    .timings
                    .and_then(|t| t.decode)
                    .map(|r| (r.tokens, r.ms))
                    .or_else(|| {
                        let [first, last] = attempt.output_ms?;
                        let span = last.saturating_sub(first);
                        (completion_tokens > 0 && span >= 200).then_some((completion_tokens, span))
                    });

                let encode_tok_s = encode_rate
                    .filter(|&(t, ms)| t > 0 && ms > 0)
                    .map(|(t, ms)| (t as f64 * 1000.0) / ms as f64);
                let decode_tok_s = decode_rate
                    .filter(|&(t, ms)| t > 0 && ms > 0)
                    .map(|(t, ms)| (t as f64 * 1000.0) / ms as f64);

                let ok = attempt.error.is_none() && (200..300).contains(&attempt.http_status);
                let row = AttemptRow {
                    session_id: self.session_id.clone(),
                    timestamp_ms: ts,
                    profile: self.profile.clone(),
                    model: self.model.clone(),
                    provider: self.provider.clone(),
                    wire: self.wire.clone(),
                    purpose: attempt.purpose,
                    attempt: attempt.attempt,
                    http_status: attempt.http_status,
                    ok,
                    error: attempt.error.clone(),
                    ms: attempt.ms,
                    ttft_ms,
                    answer_ttft_ms,
                    encode_tok_s,
                    decode_tok_s,
                    prompt_tokens,
                    cached_tokens,
                    cache_write_tokens,
                    cache_write_1h_tokens,
                    completion_tokens,
                    reasoning_tokens,
                    cost_usd,
                    cold_usd,
                    priced,
                };
                emit(&row);
                let key = bucket_key(
                    self.agg.filter.group_by,
                    ts,
                    &self.model,
                    &self.provider,
                    &self.profile,
                );
                self.agg.summary.add_attempt(&row, encode_rate, decode_rate);
                self.agg.buckets.entry(key).or_default().add_attempt(
                    &row,
                    encode_rate,
                    decode_rate,
                );
            }
            _ => {}
        }
    }
}

/// Pure analytics aggregator across any number of sessions.
pub struct Aggregator {
    filter: StatsFilter,
    sessions_scanned: u64,
    summary: Accumulator,
    buckets: BTreeMap<String, Accumulator>,
}

impl Aggregator {
    pub fn new(filter: StatsFilter) -> Self {
        Self {
            filter,
            sessions_scanned: 0,
            summary: Accumulator::default(),
            buckets: BTreeMap::new(),
        }
    }

    pub fn session(&mut self, session_id: String) -> SessionCursor<'_> {
        self.sessions_scanned += 1;
        SessionCursor {
            agg: self,
            session_id,
            created_ms: 0,
            last_ms: 0,
            profile: "default".into(),
            model: "unknown".into(),
            provider: "unknown".into(),
            wire: "unknown".into(),
        }
    }

    fn matches_base(&self, ts: u64, model: &str, provider: &str, profile: &str) -> bool {
        if let Some(since) = self.filter.since_ms
            && ts < since
        {
            return false;
        }
        if let Some(until) = self.filter.until_ms
            && ts > until
        {
            return false;
        }
        if let Some(want) = &self.filter.model
            && !model.eq_ignore_ascii_case(want)
            && !model
                .to_ascii_lowercase()
                .contains(&want.to_ascii_lowercase())
        {
            return false;
        }
        if let Some(want) = &self.filter.provider
            && !provider
                .to_ascii_lowercase()
                .contains(&want.to_ascii_lowercase())
        {
            return false;
        }
        if let Some(want) = &self.filter.profile
            && !profile.eq_ignore_ascii_case(want)
        {
            return false;
        }
        true
    }

    fn matches_attempt(
        &self,
        ts: u64,
        model: &str,
        provider: &str,
        profile: &str,
        purpose: Purpose,
    ) -> bool {
        if let Some(want) = self.filter.purpose
            && purpose != want
        {
            return false;
        }
        self.matches_base(ts, model, provider, profile)
    }

    pub fn finish(self) -> StatsReport {
        let total_cost = self.summary.cost_usd;
        let total_tokens = self
            .summary
            .prompt_tokens
            .saturating_add(self.summary.completion_tokens);
        let group_by = self.filter.group_by;
        let summary = self
            .summary
            .finish("total".into(), total_cost, total_tokens);
        let mut buckets: Vec<StatsBucket> = self
            .buckets
            .into_iter()
            .map(|(k, acc)| acc.finish(k, total_cost, total_tokens))
            .collect();

        match group_by {
            GroupBy::Day | GroupBy::Week | GroupBy::Month => {
                buckets.sort_by(|a, b| a.key.cmp(&b.key));
            }
            GroupBy::Model | GroupBy::Provider | GroupBy::Profile => {
                buckets.sort_by(|a, b| {
                    b.cost_usd
                        .total_cmp(&a.cost_usd)
                        .then_with(|| b.total_tokens.cmp(&a.total_tokens))
                        .then_with(|| a.key.cmp(&b.key))
                });
            }
        }

        StatsReport {
            group_by,
            sessions_scanned: self.sessions_scanned,
            summary,
            buckets,
        }
    }
}

fn provider_name(endpoint: &str) -> String {
    Url::parse(endpoint)
        .map(|url| url.host)
        .unwrap_or_else(|_| endpoint.to_owned())
}

fn bucket_key(group_by: GroupBy, ts_ms: u64, model: &str, provider: &str, profile: &str) -> String {
    match group_by {
        GroupBy::Model => model.to_owned(),
        GroupBy::Provider => provider.to_owned(),
        GroupBy::Profile => profile.to_owned(),
        GroupBy::Day => format_day(ts_ms),
        GroupBy::Week => format_week(ts_ms),
        GroupBy::Month => format_month(ts_ms),
    }
}

fn percentile(sorted: &[u64], pct: u64) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = ((sorted.len() - 1) as u64 * pct / 100) as usize;
    Some(sorted[idx])
}

/// Parses `--since` / `--until` values: `YYYY-MM-DD`, `<N>d`, `<N>h`, or `all`.
/// `end_of_day` shifts bare `YYYY-MM-DD` dates to `23:59:59.999` UTC for `--until`.
pub fn parse_time_bound(text: &str, now_ms: u64, end_of_day: bool) -> Result<Option<u64>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
        return Ok(None);
    }
    if let Some(days) = trimmed.strip_suffix('d')
        && let Ok(n) = days.parse::<u64>()
    {
        return Ok(Some(now_ms.saturating_sub(n.saturating_mul(MS_PER_DAY))));
    }
    if let Some(hours) = trimmed.strip_suffix('h')
        && let Ok(n) = hours.parse::<u64>()
    {
        return Ok(Some(now_ms.saturating_sub(n.saturating_mul(MS_PER_HOUR))));
    }
    if let Some(days) = parse_ymd(trimmed) {
        let base = (days as u64).saturating_mul(MS_PER_DAY);
        let ms = if end_of_day {
            base.saturating_add(MS_PER_DAY - 1)
        } else {
            base
        };
        return Ok(Some(ms));
    }
    Err(format!(
        "invalid time bound {text:?}; use YYYY-MM-DD, <N>d, <N>h, or all"
    ))
}

fn parse_ymd(s: &str) -> Option<i64> {
    let mut parts = s.split('-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) || y < 1970 {
        return None;
    }
    let days = days_from_civil(y, m, d);
    (days >= 0).then_some(days)
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m_adj = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * m_adj + 2) / 5 + u64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Howard Hinnant's days-to-civil algorithm (UTC year, month, day).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    (y, m as u32, d as u32)
}

pub fn format_day(ts_ms: u64) -> String {
    let (y, m, d) = civil_from_days((ts_ms / MS_PER_DAY) as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn format_month(ts_ms: u64) -> String {
    let (y, m, _) = civil_from_days((ts_ms / MS_PER_DAY) as i64);
    format!("{y:04}-{m:02}")
}

pub fn format_week(ts_ms: u64) -> String {
    // Anchor to Monday of the UTC week (1970-01-01 was Thursday -> +3).
    let days = (ts_ms / MS_PER_DAY) as i64;
    let dow = (days + 3).rem_euclid(7);
    let monday = days - dow;
    let (y, m, d) = civil_from_days(monday);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Formats a `StatsReport` as clean, aligned plain-text tables for CLI and TUI.
pub fn render_text(report: &StatsReport) -> String {
    use std::fmt::Write;
    let s = &report.summary;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Sessions: {} scanned ({} matched) | Requests: {} ({} ok, {} failed, {} retried) | Tools: {} ({} failed)",
        report.sessions_scanned,
        s.sessions,
        s.requests,
        s.ok_requests,
        s.failed_requests,
        s.retried_requests,
        s.tool_calls,
        s.tool_failures
    );
    let _ = writeln!(
        out,
        "Tokens:   {} total ({} in, {} cached [{:.1}%], {} cache-write, {} out, {} reasoning)",
        fmt_count(s.total_tokens),
        fmt_count(s.prompt_tokens),
        fmt_count(s.cached_tokens),
        s.cache_hit_pct,
        fmt_count(s.cache_write_tokens),
        fmt_count(s.completion_tokens),
        fmt_count(s.reasoning_tokens),
    );
    let _ = writeln!(
        out,
        "Cost:     ${:.4} (est. cache savings ${:.4}) | TTFT p50/p95: {}/{} | Speed enc/dec: {}/{}",
        s.cost_usd,
        s.cache_saved_usd,
        fmt_ms(s.ttft_p50_ms),
        fmt_ms(s.ttft_p95_ms),
        fmt_rate(s.avg_encode_tok_s),
        fmt_rate(s.avg_decode_tok_s),
    );

    if report.buckets.is_empty() {
        let _ = writeln!(out, "\nNo matching requests.");
        return out;
    }

    let key_w = report
        .buckets
        .iter()
        .map(|b| b.key.len())
        .max()
        .unwrap_or(5)
        .max(report.group_by.label().len())
        .min(36);

    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "{:<key_w$}  {:>5}  {:>9}  {:>5}  {:>6}  {:>9}  {:>5}  {:>7}  {:>8}",
        report.group_by.label(),
        "reqs",
        "tokens",
        "tok%",
        "cache%",
        "cost",
        "cost%",
        "ttft50",
        "dec t/s",
    );
    let _ = writeln!(out, "{}", "-".repeat(key_w + 68));
    for b in &report.buckets {
        let key = if b.key.len() > key_w {
            format!("{}…", lh_core::text::prefix(&b.key, key_w - 1))
        } else {
            b.key.clone()
        };
        let _ = writeln!(
            out,
            "{:<key_w$}  {:>5}  {:>9}  {:>4.1}%  {:>5.1}%  {:>9}  {:>4.1}%  {:>7}  {:>8}",
            key,
            b.requests,
            fmt_count(b.total_tokens),
            b.token_share_pct,
            b.cache_hit_pct,
            format!("${:.4}", b.cost_usd),
            b.cost_share_pct,
            fmt_ms(b.ttft_p50_ms),
            fmt_rate(b.avg_decode_tok_s),
        );
    }
    out
}

fn fmt_count(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1e6)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}

fn fmt_ms(ms: Option<u64>) -> String {
    match ms {
        None => "-".into(),
        Some(ms) if ms >= 10_000 => format!("{:.1}s", ms as f64 / 1000.0),
        Some(ms) if ms >= 1_000 => format!("{:.2}s", ms as f64 / 1000.0),
        Some(ms) => format!("{ms}ms"),
    }
}

fn fmt_rate(rate: Option<f64>) -> String {
    match rate {
        None => "-".into(),
        Some(r) => format!("{r:.1}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Header;
    use lh_core::{
        model::{Dialect, Wire},
        record::{Attempt, Frame, Settings},
        usage::{Rate, Speed, Usage},
    };

    #[test]
    fn aggregates_tokens_cache_cost_ttft_speeds_and_date_filters() {
        let day1 = parse_time_bound("2026-04-01", 0, false).unwrap().unwrap();
        let day2 = parse_time_bound("2026-04-02", 0, false).unwrap().unwrap();
        assert_eq!(format_day(day1), "2026-04-01");
        assert_eq!(format_month(day2), "2026-04");

        let mut agg = Aggregator::new(StatsFilter {
            since_ms: Some(day1),
            until_ms: parse_time_bound("2026-04-02", 0, true).unwrap(),
            group_by: GroupBy::Model,
            ..StatsFilter::default()
        });
        let mut cursor = agg.session("s1".into());
        let mut rows = Vec::new();
        cursor.record(
            &Record::Session(Header {
                version: crate::record::VERSION,
                created_ms: day1,
                directory: "/".into(),
                shells: Vec::new(),
            }),
            &mut |r| rows.push(r.clone()),
        );
        cursor.record(
            &Record::Settings(Settings {
                name: None,
                profile: "dev".into(),
                effort: None,
                shells: None,
                off: BTreeMap::new(),
                agent_descriptions: BTreeMap::new(),
            }),
            &mut |r| rows.push(r.clone()),
        );
        cursor.record(
            &Record::Frame(Frame {
                endpoint: "https://api.anthropic.com/v1/messages".into(),
                wire: Wire::AnthropicMessages,
                dialect: Dialect::Standard,
                model: "claude-opus".into(),
                max_tokens: None,
                instructions: String::new(),
                tools: Vec::new(),
                extra_body: None,
                cache_ttl: None,
            }),
            &mut |r| rows.push(r.clone()),
        );
        cursor.record(
            &Record::Attempt(Attempt {
                purpose: Purpose::Reply,
                attempt: 1,
                http_status: 200,
                ms: 3000,
                output_ms: Some([500, 2500]),
                answer_ms: Some([800, 2500]),
                usage: Some(Usage {
                    prompt_tokens: 1000,
                    completion_tokens: 200,
                    cached_tokens: 800.into(),
                    cache_write_tokens: 100.into(),
                    cache_write_1h_tokens: None,
                    reasoning_tokens: 50.into(),
                    cost_usd: Some(0.05),
                }),
                timings: Some(Speed {
                    encode: Some(Rate {
                        tokens: 200,
                        ms: 100,
                        measured: false,
                    }),
                    decode: None,
                }),
                cold_usd_estimate: Some(0.15),
                ended_unix_ms: day1 + 1000,
                ..Attempt::default()
            }),
            &mut |r| rows.push(r.clone()),
        );

        let report = agg.finish();
        assert_eq!(rows.len(), 1);
        assert_eq!(report.summary.requests, 1);
        assert_eq!(report.summary.cache_hit_pct, 80.0);
        assert!((report.summary.cost_usd - 0.05).abs() < 1e-9);
        assert!((report.summary.cache_saved_usd - 0.10).abs() < 1e-9);
        assert_eq!(report.summary.ttft_p50_ms, Some(500));
        assert_eq!(report.summary.answer_ttft_p50_ms, Some(800));
        assert!((report.summary.avg_encode_tok_s.unwrap() - 2000.0).abs() < 1e-6);
        assert!((report.summary.avg_decode_tok_s.unwrap() - 100.0).abs() < 1e-6);
        assert_eq!(report.buckets.len(), 1);
        assert_eq!(report.buckets[0].key, "claude-opus");
        assert!(render_text(&report).contains("claude-opus"));
    }
}
