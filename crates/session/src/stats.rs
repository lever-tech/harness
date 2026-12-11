//! Pure, portable usage, cost, cache, latency, and speed analytics over session logs.
//!
//! Feeds CLI (`lh stats`), `lh serve` (`GET /api/stats`), and TUI (`/stats`)
//! from one shared aggregation core without duplicating math or I/O.
use crate::record::Record;
use lh_core::{
    conversation::{Role, Status},
    model::Wire,
    record::{Attempt, Purpose},
    url::Url,
    usage::{Usage, money},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const MS_PER_HOUR: u64 = 3_600_000;
const MS_PER_DAY: u64 = 86_400_000;
/// The shortest prefix a provider caches: below it a miss costs nothing.
const CACHE_MISS_MIN_TOKENS: u64 = 1_024;
/// How long a prefix may have gone unwatched and still be expected warm: the
/// longest TTL lh can buy, an hour.
const CACHE_WARM_MS: u64 = MS_PER_HOUR;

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
    /// The range the caller asked for, as it was given (`7d`, `2026-04-01`):
    /// shown in a title and never parsed. None is all time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub profile: Option<String>,
    pub purpose: Option<Purpose>,
    pub group_by: GroupBy,
}

/// Where an attempt's price came from, and whether it has one at all: an
/// attempt is exactly one of these, so the three counts add up to the
/// attempts they are reported beside.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Price {
    /// The provider accounted for the request itself.
    Reported,
    /// The provider reported no price, and the local estimate took its place.
    Estimated,
}

impl Price {
    /// The one price of an attempt: the provider's, else the estimate
    /// recorded with it. A zero the provider reported against real tokens is
    /// a hole in its accounting, as `Usage::reports_cost` says, so it is no
    /// price and the estimate stands in.
    fn of(attempt: &Attempt) -> Option<(f64, Self)> {
        let sane = |cost: &f64| cost.is_finite() && (0.0..=1_000_000.0).contains(cost);
        let reported = attempt
            .usage
            .filter(Usage::reports_cost)
            .and_then(|usage| usage.cost_usd)
            .filter(sane);
        let estimated = attempt.cost_usd_estimate.filter(sane);

        match reported {
            Some(cost) => Some((cost, Self::Reported)),
            None => estimated.map(|cost| (cost, Self::Estimated)),
        }
    }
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
    /// What the attempt cost: the provider's price or the local estimate,
    /// and zero where neither priced it.
    pub cost_usd: f64,
    pub cold_usd: f64,
    /// How it was priced, or nothing where it was not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<Price>,
    /// A prefix an earlier attempt had already sent was written again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_miss: bool,
}

/// Aggregated metrics for either the overall summary or one grouped bucket.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct StatsBucket {
    pub key: String,
    /// Logs with an attempt in this bucket.
    pub logs: u64,
    /// Every exchange with the model, a retry counted again.
    pub attempts: u64,
    pub ok_attempts: u64,
    pub failed_attempts: u64,
    pub retried_attempts: u64,
    /// The requests those attempts answer: a retry is the same request.
    pub requests: u64,
    pub reply_attempts: u64,
    pub summary_attempts: u64,
    pub warm_attempts: u64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    /// The part of them the provider keeps for an hour, and the rest, which
    /// it keeps for five minutes and charges less for.
    pub cache_write_1h_tokens: u64,
    pub cache_write_5m_tokens: u64,
    pub completion_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub cache_hit_pct: f64,
    /// Attempts that re-wrote a prefix an earlier one had already sent.
    pub cache_misses: u64,
    /// How long before the report the last of them ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_miss_age_ms: Option<u64>,
    /// The tokens those attempts wrote a second time.
    pub recached_tokens: u64,
    /// The spend of every attempt that had a price. A lower bound when
    /// `unpriced` is not zero.
    pub cost_usd: f64,
    /// `cost_usd` as `money` writes it, `≥` and all, or nothing where no
    /// attempt was priced: the one form every surface shows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<String>,
    /// What the provider's cache saved against sending the prefix cold, at
    /// local rates.
    pub cache_saved_usd: f64,
    /// That saving as `money` writes it, absent where nothing was saved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_saved: Option<String>,
    pub priced: u64,
    pub estimated: u64,
    pub unpriced: u64,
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
    /// The range asked for, as it was given; None is all time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range: Option<String>,
    /// The purpose the caller picked, if one: a view of one purpose leaves
    /// tool calls out, so its surfaces say why they hold none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purpose: Option<Purpose>,
    /// Log files read.
    pub logs_scanned: u64,
    /// Lines no reader could take: their attempts are missing from every
    /// count, so the report says how many.
    pub skipped_lines: u64,
    /// Attempts in the logs read, before any filter: what an empty report
    /// is empty against.
    pub all_time_attempts: u64,
    pub summary: StatsBucket,
    pub buckets: Vec<StatsBucket>,
}

impl StatsReport {
    /// What was asked for, for a title: the range as given, or all time.
    pub fn scope(&self) -> String {
        self.range.clone().unwrap_or_else(|| "all time".to_owned())
    }
}

#[derive(Default)]
struct Accumulator {
    logs: BTreeSet<String>,
    attempts: u64,
    ok_attempts: u64,
    failed_attempts: u64,
    retried_attempts: u64,
    reply_attempts: u64,
    summary_attempts: u64,
    warm_attempts: u64,
    prompt_tokens: u64,
    cached_tokens: u64,
    cache_write_tokens: u64,
    cache_write_1h_tokens: u64,
    completion_tokens: u64,
    reasoning_tokens: u64,
    cache_misses: u64,
    last_miss_end_ms: u64,
    recached_tokens: u64,
    priced: u64,
    estimated: u64,
    unpriced: u64,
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
        self.logs.insert(row.session_id.clone());
        self.attempts += 1;
        if row.ok {
            self.ok_attempts += 1;
        } else {
            self.failed_attempts += 1;
        }
        if row.attempt > 1 {
            self.retried_attempts += 1;
        }
        match row.purpose {
            Purpose::Reply => self.reply_attempts += 1,
            Purpose::Summary => self.summary_attempts += 1,
            Purpose::Warm => self.warm_attempts += 1,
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
        // Savings are the difference between the prompt sent cold and what it
        // cost; an attempt nobody priced has neither side, so it books none.
        match row.price {
            Some(price) => {
                self.cost_usd += row.cost_usd;
                if price == Price::Reported {
                    self.priced += 1;
                } else {
                    self.estimated += 1;
                }
                if row.cold_usd > row.cost_usd {
                    self.cache_saved_usd += row.cold_usd - row.cost_usd;
                }
            }
            None => self.unpriced += 1,
        }
        if row.cache_miss {
            self.cache_misses += 1;
            self.recached_tokens = self.recached_tokens.saturating_add(row.cache_write_tokens);
            self.last_miss_end_ms = self.last_miss_end_ms.max(row.timestamp_ms);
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

    fn finish(
        mut self,
        key: String,
        now_ms: u64,
        total_cost: f64,
        total_tokens_all: u64,
    ) -> StatsBucket {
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

        let any_price = self.priced + self.estimated > 0;
        let cost = money(self.cost_usd, any_price, self.unpriced > 0);
        let cache_saved = match self.cache_saved_usd > 0.0 {
            true => money(self.cache_saved_usd, true, false),
            false => None,
        };

        StatsBucket {
            key,
            logs: self.logs.len() as u64,
            attempts: self.attempts,
            ok_attempts: self.ok_attempts,
            failed_attempts: self.failed_attempts,
            retried_attempts: self.retried_attempts,
            requests: self.attempts.saturating_sub(self.retried_attempts),
            reply_attempts: self.reply_attempts,
            summary_attempts: self.summary_attempts,
            warm_attempts: self.warm_attempts,
            prompt_tokens: self.prompt_tokens,
            cached_tokens: self.cached_tokens,
            cache_write_tokens: self.cache_write_tokens,
            cache_write_1h_tokens: self.cache_write_1h_tokens,
            cache_write_5m_tokens: self
                .cache_write_tokens
                .saturating_sub(self.cache_write_1h_tokens),
            completion_tokens: self.completion_tokens,
            reasoning_tokens: self.reasoning_tokens,
            total_tokens,
            cache_hit_pct,
            cache_misses: self.cache_misses,
            last_miss_age_ms: (self.cache_misses > 0)
                .then(|| now_ms.saturating_sub(self.last_miss_end_ms)),
            recached_tokens: self.recached_tokens,
            cost_usd: self.cost_usd,
            cost,
            cache_saved_usd: self.cache_saved_usd,
            cache_saved,
            priced: self.priced,
            estimated: self.estimated,
            unpriced: self.unpriced,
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

/// The largest prefix this session has sent, and when it last did: what a
/// later attempt expects the provider to still hold.
#[derive(Clone, Copy, Debug)]
struct Warm {
    tokens: u64,
    ended_ms: u64,
}

/// A record as stats reads it when the log's version is one this build cannot
/// read whole. Only a frame: its model, endpoint and wire are what an attempt
/// is named after, and a field a later version dropped (v29's `effort`, which
/// `deny_unknown_fields` refuses) is exactly what would lose them.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Loose {
    Frame(LooseFrame),
}

#[derive(Deserialize)]
struct LooseFrame {
    endpoint: String,
    wire: Wire,
    model: String,
}

/// A line's own name, when nothing else of it can be read: what tells a
/// record whose loss costs these counts something from one they never count.
#[derive(Deserialize)]
struct Named {
    #[serde(rename = "type")]
    kind: String,
}

impl Named {
    /// Whether stats counts anything of a record of this kind: the kinds
    /// `SessionCursor::record` reads, and no other. A grant, a policy, a
    /// prompt, an edit and a turn's end hold nothing of these counts, so a
    /// version that changed them loses nothing here.
    fn counted(&self) -> bool {
        matches!(
            self.kind.as_str(),
            "session" | "frame" | "settings" | "message" | "started" | "attempt"
        )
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
    warm: Option<Warm>,
}

impl<'a> SessionCursor<'a> {
    /// Reads one line of a log, whatever version wrote it: a record this build
    /// knows whole, and failing that the frame an older version wrote. A line
    /// of a kind these counts read that neither takes is counted, never
    /// dropped in silence — what it held is missing, and the report says how
    /// much. A record no count reads is no loss, and is passed over.
    pub fn line(&mut self, line: &str, emit: &mut dyn FnMut(&AttemptRow)) {
        if let Ok(record) = serde_json::from_str::<Record>(line) {
            self.record(&record, emit);
        } else if let Ok(Loose::Frame(frame)) = serde_json::from_str::<Loose>(line) {
            self.frame(&frame.model, &frame.endpoint, frame.wire);
        } else {
            let counted = match serde_json::from_str::<Named>(line) {
                Ok(named) => named.counted(),
                // Not JSON at all: it may be an attempt cut short, so its
                // loss is counted rather than assumed to be none.
                Err(_) => true,
            };

            if counted {
                self.agg.skipped_lines += 1;
            }
        }
    }

    /// The frame's facts, however it was read.
    fn frame(&mut self, model: &str, endpoint: &str, wire: Wire) {
        self.model = model.to_owned();
        self.provider = provider_name(endpoint);
        self.wire = wire.as_str().to_owned();
    }

    /// Whether this attempt wrote a prefix an earlier one had already sent,
    /// and what it leaves for the next attempt to expect warm.
    ///
    /// A miss needs all of: a prefix of at least `CACHE_MISS_MIN_TOKENS`
    /// already sent by this session; an end for both exchanges within
    /// `CACHE_WARM_MS` of each other, so the provider should still hold it; a
    /// prompt no shorter than that prefix, so it still begins with it; under a
    /// tenth of it read back; and most of the prompt written again. A context
    /// a compaction or an edit rewrote is shorter than the prefix it replaced,
    /// and is no miss.
    fn missed(&mut self, prompt: u64, read: u64, write: u64, ended_ms: u64) -> bool {
        let miss = self.warm.is_some_and(|warm| {
            warm.tokens >= CACHE_MISS_MIN_TOKENS
                && ended_ms > 0
                && ended_ms.saturating_sub(warm.ended_ms) <= CACHE_WARM_MS
                && prompt >= warm.tokens
                && read.saturating_mul(10) < warm.tokens
                && write.saturating_mul(2) >= prompt
        });
        let grown = prompt > self.warm.map_or(0, |warm| warm.tokens);

        if grown && ended_ms > 0 {
            self.warm = Some(Warm {
                tokens: prompt,
                ended_ms,
            });
        }
        miss
    }

    pub fn record(&mut self, record: &Record, emit: &mut dyn FnMut(&AttemptRow)) {
        match record {
            Record::Session(header) => {
                self.created_ms = header.created_ms;
                self.last_ms = header.created_ms;
            }
            Record::Frame(frame) => self.frame(&frame.model, &frame.endpoint, frame.wire),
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
                // A purpose is a request's, and a tool call is none: a view
                // that picks one leaves tools out rather than count them
                // under it.
                if self.agg.filter.purpose.is_some() {
                    return;
                }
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
                let usage = attempt.usage;
                let prompt_tokens = usage.map_or(0, |u| u.prompt_tokens);
                let cached_tokens = usage.and_then(|u| u.cached_tokens).unwrap_or(0);
                let cache_write_tokens = usage.and_then(|u| u.cache_write_tokens).unwrap_or(0);
                let cache_write_1h_tokens =
                    usage.and_then(|u| u.cache_write_1h_tokens).unwrap_or(0);
                let completion_tokens = usage.map_or(0, |u| u.completion_tokens);
                let reasoning_tokens = usage.and_then(|u| u.reasoning_tokens).unwrap_or(0);
                let (cost_usd, price) = match Price::of(attempt) {
                    Some((cost, price)) => (cost, Some(price)),
                    None => (0.0, None),
                };
                let cold_usd = attempt
                    .cold_usd_estimate
                    .filter(|c| c.is_finite() && *c >= 0.0)
                    .unwrap_or(0.0);

                self.agg.all_time_attempts += 1;
                // The cache is the session's, not the filter's: whether a
                // prefix was warm is settled before any view picks attempts.
                let cache_miss = self.missed(
                    prompt_tokens,
                    cached_tokens,
                    cache_write_tokens,
                    attempt.ended_unix_ms,
                );
                if !self.agg.matches_attempt(
                    ts,
                    &self.model,
                    &self.provider,
                    &self.profile,
                    attempt.purpose,
                ) {
                    return;
                }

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
                    price,
                    cache_miss,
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
    logs_scanned: u64,
    skipped_lines: u64,
    all_time_attempts: u64,
    summary: Accumulator,
    buckets: BTreeMap<String, Accumulator>,
}

impl Aggregator {
    pub fn new(filter: StatsFilter) -> Self {
        Self {
            filter,
            logs_scanned: 0,
            skipped_lines: 0,
            all_time_attempts: 0,
            summary: Accumulator::default(),
            buckets: BTreeMap::new(),
        }
    }

    pub fn session(&mut self, session_id: String) -> SessionCursor<'_> {
        self.logs_scanned += 1;
        SessionCursor {
            agg: self,
            session_id,
            created_ms: 0,
            last_ms: 0,
            profile: "default".into(),
            model: "unknown".into(),
            provider: "unknown".into(),
            wire: "unknown".into(),
            warm: None,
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

    /// The report, with ages counted back from `now_ms`: the aggregator holds
    /// no clock of its own.
    pub fn finish(self, now_ms: u64) -> StatsReport {
        let total_cost = self.summary.cost_usd;
        let total_tokens = self
            .summary
            .prompt_tokens
            .saturating_add(self.summary.completion_tokens);
        let group_by = self.filter.group_by;
        let summary = self
            .summary
            .finish("total".into(), now_ms, total_cost, total_tokens);
        let mut buckets: Vec<StatsBucket> = self
            .buckets
            .into_iter()
            .map(|(k, acc)| acc.finish(k, now_ms, total_cost, total_tokens))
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
            range: self.filter.range,
            purpose: self.filter.purpose,
            logs_scanned: self.logs_scanned,
            skipped_lines: self.skipped_lines,
            all_time_attempts: self.all_time_attempts,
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

/// One column of the grouped table: what it is called, the width its widest
/// cell and its heading need, and the cell itself.
struct Column {
    head: &'static str,
    width: usize,
    cell: fn(&StatsBucket) -> String,
}

/// The columns of the grouped table, in the order they are shown, without the
/// key. The speed goes first when the page is too narrow, then the cache
/// share: the summary above has already said both in one number.
fn columns(speed: bool, cache: bool) -> Vec<Column> {
    let mut columns = vec![
        Column {
            head: "attempts",
            width: 0,
            cell: |b| fmt_number(b.attempts),
        },
        Column {
            head: "tokens",
            width: 0,
            cell: |b| fmt_count(b.total_tokens),
        },
    ];
    if cache {
        columns.push(Column {
            head: "cache",
            width: 0,
            cell: |b| match b.prompt_tokens {
                0 => "-".into(),
                _ => format!("{:.0}%", b.cache_hit_pct),
            },
        });
    }
    columns.push(Column {
        head: "cost",
        width: 0,
        cell: |b| b.cost.clone().unwrap_or_else(|| "-".into()),
    });
    columns.push(Column {
        head: "ttft50",
        width: 0,
        cell: |b| fmt_ms(b.ttft_p50_ms),
    });
    if speed {
        columns.push(Column {
            head: "dec t/s",
            width: 0,
            cell: |b| fmt_rate(b.avg_decode_tok_s),
        });
    }
    columns
}

/// A table as it is written, its heading, its rule, and its rows.
struct Table {
    head: String,
    rows: Vec<String>,
}

impl Table {
    fn build(report: &StatsReport, key_w: usize, speed: bool, cache: bool) -> Self {
        let mut columns = columns(speed, cache);
        for column in &mut columns {
            let cells = report.buckets.iter().map(|b| (column.cell)(b));
            column.width = cells
                .map(|cell| cell.chars().count())
                .chain([column.head.chars().count()])
                .max()
                .unwrap_or(0);
        }

        let head = row(
            report.group_by.label(),
            key_w,
            columns.iter().map(|c| (c.head.to_owned(), c.width)),
        );
        let rows = report
            .buckets
            .iter()
            .map(|b| {
                let key = clipped(&b.key, key_w);
                let cells = columns.iter().map(|c| ((c.cell)(b), c.width));
                row(&key, key_w, cells)
            })
            .collect();

        Self { head, rows }
    }

    /// How many columns the widest line takes. Every cell is inside its
    /// column's width and the key inside the key column's, so this is the
    /// heading's own: the rule below it is the table's width.
    fn width(&self) -> usize {
        self.head.chars().count()
    }
}

/// A row: its key padded to the key column, then each cell inside its own.
fn row(key: &str, key_w: usize, cells: impl Iterator<Item = (String, usize)>) -> String {
    let mut out = format!("{key:<key_w$}");

    for (cell, width) in cells {
        out.push_str("  ");
        out.push_str(&format!("{cell:>width$}"));
    }
    out
}

/// A key cut to the column, so a long model name cannot push the numbers.
fn clipped(key: &str, key_w: usize) -> String {
    match key.chars().count() > key_w {
        true => format!("{}…", lh_core::text::prefix(key, key_w - 1)),
        false => key.to_owned(),
    }
}

/// Formats a `StatsReport` for a page `width` columns wide: the summary first,
/// one line per fact, then a row per bucket. A column that does not fit is
/// dropped rather than wrapped, so no line ever breaks in two.
pub fn render_text(report: &StatsReport, width: usize) -> String {
    use std::fmt::Write;
    let s = &report.summary;

    // Nothing matched: one line, said once, and how much there was to match.
    if s.attempts == 0 {
        return format!(
            "no attempts match ({} in all time)\n",
            fmt_number(report.all_time_attempts)
        );
    }

    let mut out = String::new();
    let estimated = match s.estimated > 0 {
        true => " · est. from local rates",
        false => "",
    };
    let _ = writeln!(out, "usage · {}{estimated}", report.scope());
    if report.skipped_lines > 0 {
        let _ = writeln!(
            out,
            "  {:<8}  {} log lines could not be read; what they held is missing from these counts",
            "skipped",
            fmt_number(report.skipped_lines),
        );
    }
    let _ = writeln!(
        out,
        "  {:<8}  {attempts}  {ok} ok · {failed} failed · {retried} retried ({requests})",
        "attempts",
        attempts = fmt_number(s.attempts),
        ok = fmt_number(s.ok_attempts),
        failed = fmt_number(s.failed_attempts),
        retried = fmt_number(s.retried_attempts),
        requests = plural(s.requests, "request", "requests"),
    );
    // A purpose and a tool call are counted of every attempt or of no view at
    // all: a view that picks one purpose holds neither, and a row of zeros
    // would read as a session that spent none.
    if report.purpose.is_none() {
        let _ = writeln!(
            out,
            "  {:<8}  reply {} · summary {} · warm {}",
            "purpose",
            fmt_number(s.reply_attempts),
            fmt_number(s.summary_attempts),
            fmt_number(s.warm_attempts),
        );
    }
    let mut written = format!("write {}", fmt_count(s.cache_write_tokens));
    if s.cache_write_1h_tokens > 0 {
        written.push_str(&format!(" · 1h {}", fmt_count(s.cache_write_1h_tokens)));
    }
    if s.cache_write_5m_tokens > 0 {
        written.push_str(&format!(" · 5m {}", fmt_count(s.cache_write_5m_tokens)));
    }
    let _ = writeln!(
        out,
        "  {:<8}  {total}   in {prompt} (read {read} · {written}) · out {completion}",
        "tokens",
        total = fmt_count(s.total_tokens),
        prompt = fmt_count(s.prompt_tokens),
        read = fmt_count(s.cached_tokens),
        completion = fmt_count(s.completion_tokens),
    );
    let _ = writeln!(
        out,
        "  {:<8}  {cost}  {} priced · {} estimated · {} unpriced",
        "cost",
        fmt_number(s.priced),
        fmt_number(s.estimated),
        fmt_number(s.unpriced),
        cost = s.cost.as_deref().unwrap_or("-"),
    );
    let read = match s.prompt_tokens {
        0 => "-".to_owned(),
        _ => format!("{:.0}%", s.cache_hit_pct),
    };
    let mut kept = format!("{read} read");
    if let Some(saved) = &s.cache_saved {
        kept.push_str(&format!(" · ~{saved} saved"));
    }
    let misses = plural(s.cache_misses, "miss", "misses");
    let recached = fmt_count(s.recached_tokens);
    match (s.cache_misses, s.last_miss_age_ms) {
        (0, _) => kept.push_str(&format!(" · {misses}")),
        (_, Some(age)) => kept.push_str(&format!(
            " · {misses} (last {} ago, {recached} re-cached)",
            fmt_age(age)
        )),
        (_, None) => kept.push_str(&format!(" · {misses} ({recached} re-cached)")),
    }
    let _ = writeln!(out, "  {:<8}  {kept}", "cache");
    let _ = writeln!(
        out,
        "  {:<8}  ttft p50 {} / p95 {} · decode {} t/s",
        "latency",
        fmt_ms(s.ttft_p50_ms),
        fmt_ms(s.ttft_p95_ms),
        fmt_rate(s.avg_decode_tok_s),
    );
    if report.purpose.is_none() {
        let _ = writeln!(
            out,
            "  {:<8}  {} · {} failed",
            "tools",
            plural(s.tool_calls, "call", "calls"),
            fmt_number(s.tool_failures),
        );
    }

    if report.buckets.is_empty() {
        return out;
    }

    let key_w = report
        .buckets
        .iter()
        .map(|b| b.key.chars().count())
        .max()
        .unwrap_or(5)
        .max(report.group_by.label().len())
        .min(36);

    // The whole table, and then one column fewer at a time: the speed, then
    // the cache share, until what is left fits the page.
    let (mut speed, mut cache) = (true, true);
    let mut table = Table::build(report, key_w, speed, cache);
    while table.width() > width {
        if speed {
            speed = false;
        } else if cache {
            cache = false;
        } else {
            break;
        }
        table = Table::build(report, key_w, speed, cache);
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "{}", table.head);
    let _ = writeln!(out, "{}", "-".repeat(table.width()));
    for line in &table.rows {
        let _ = writeln!(out, "{line}");
    }
    out
}

/// A count with its thousands set apart, as every count but a token total is
/// written: `111,036`.
pub fn fmt_number(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);

    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// A token total, short: `519.5K`, `10.54B`.
pub fn fmt_count(n: u64) -> String {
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

pub fn fmt_ms(ms: Option<u64>) -> String {
    match ms {
        None => "-".into(),
        Some(ms) if ms >= 10_000 => format!("{:.1}s", ms as f64 / 1000.0),
        Some(ms) if ms >= 1_000 => format!("{:.2}s", ms as f64 / 1000.0),
        Some(ms) => format!("{ms}ms"),
    }
}

pub fn fmt_rate(rate: Option<f64>) -> String {
    match rate {
        None => "-".into(),
        Some(r) => format!("{r:.1}"),
    }
}

/// How long ago, short: `6m`, `3h`, `2d`.
pub fn fmt_age(ms: u64) -> String {
    let seconds = ms / 1000;

    match seconds {
        s if s < 60 => format!("{s}s"),
        s if s < 3_600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3_600),
        s => format!("{}d", s / 86_400),
    }
}

/// One of a thing, or however many: `1 miss`, `3 misses`.
pub fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{} {}", fmt_number(n), if n == 1 { one } else { many })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::Header;
    use lh_core::{
        model::Dialect,
        record::{Attempt, Frame, Settings},
        usage::{Rate, Speed, Usage},
    };

    /// A clock the tests hold still: no test reads the wall.
    const NOW: u64 = 1_800_000_000_000;

    fn frame(model: &str) -> Record {
        Record::Frame(Frame {
            endpoint: "https://api.anthropic.com/v1/messages".into(),
            wire: Wire::AnthropicMessages,
            dialect: Dialect::Standard,
            model: model.into(),
            max_tokens: None,
            instructions: String::new(),
            tools: Vec::new(),
            extra_body: None,
            cache_ttl: None,
        })
    }

    fn settings(profile: &str) -> Record {
        Record::Settings(Settings {
            name: None,
            profile: profile.into(),
            effort: None,
            shells: None,
            off: BTreeMap::new(),
            agent_descriptions: BTreeMap::new(),
        })
    }

    fn usage(prompt: u64, read: u64, write: u64, cost: Option<f64>) -> Usage {
        Usage {
            prompt_tokens: prompt,
            completion_tokens: 10,
            cached_tokens: Some(read),
            cache_write_tokens: Some(write),
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
            cost_usd: cost,
        }
    }

    /// One exchange, ended at `ended_ms`, priced the way the provider did.
    fn attempt(usage: Option<Usage>, ended_ms: u64) -> Record {
        Record::Attempt(Attempt {
            http_status: 200,
            ms: 1000,
            output_ms: Some([200, 900]),
            answer_ms: Some([300, 900]),
            usage,
            ended_unix_ms: ended_ms,
            body_sha256: "0".repeat(16),
            ..Attempt::default()
        })
    }

    /// Reads `records` as the log of one session, line by line, as `lh stats`
    /// reads a log.
    fn read(agg: &mut Aggregator, id: &str, records: &[Record], rows: &mut Vec<AttemptRow>) {
        let mut cursor = agg.session(id.into());

        for record in records {
            let line = serde_json::to_string(record).unwrap();
            cursor.line(&line, &mut |row| rows.push(row.clone()));
        }
    }

    fn report_of(records: &[Record]) -> StatsReport {
        report_of_at(records, NOW)
    }

    /// A report whose ages are counted back from `now`: the aggregator holds
    /// no clock, so a test holds it still.
    fn report_of_at(records: &[Record], now: u64) -> StatsReport {
        let mut agg = Aggregator::new(StatsFilter::default());
        read(&mut agg, "s1", records, &mut Vec::new());
        agg.finish(now)
    }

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
            range: Some("2026-04-01".into()),
            ..StatsFilter::default()
        });
        let records = [
            Record::Session(Header {
                version: crate::record::VERSION,
                created_ms: day1,
                directory: "/".into(),
                shells: Vec::new(),
            }),
            settings("dev"),
            frame("claude-opus"),
            Record::Attempt(Attempt {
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
        ];
        let mut rows = Vec::new();
        read(&mut agg, "s1", &records, &mut rows);

        let report = agg.finish(NOW);
        assert_eq!(rows.len(), 1);
        assert_eq!(report.summary.attempts, 1);
        assert_eq!(report.summary.requests, 1);
        assert_eq!(report.summary.priced, 1);
        assert_eq!(report.summary.cache_hit_pct, 80.0);
        assert!((report.summary.cost_usd - 0.05).abs() < 1e-9);
        assert!((report.summary.cache_saved_usd - 0.10).abs() < 1e-9);
        assert_eq!(report.summary.ttft_p50_ms, Some(500));
        assert_eq!(report.summary.answer_ttft_p50_ms, Some(800));
        assert!((report.summary.avg_encode_tok_s.unwrap() - 2000.0).abs() < 1e-6);
        assert!((report.summary.avg_decode_tok_s.unwrap() - 100.0).abs() < 1e-6);
        assert_eq!(report.buckets.len(), 1);
        assert_eq!(report.buckets[0].key, "claude-opus");
        assert_eq!(report.scope(), "2026-04-01");

        let page = render_text(&report, 80);
        assert!(page.contains("claude-opus"), "{page}");
        assert!(page.contains("usage · 2026-04-01"), "{page}");
    }

    #[test]
    fn a_zero_the_provider_reported_takes_the_local_estimate() {
        // OpenRouter accounts for a request with a `0.00` against real tokens:
        // a hole in its arithmetic, no free request. The estimate recorded
        // beside it is the price, and the report says which it was.
        let cost = attempt(Some(usage(1000, 0, 0, Some(0.0))), NOW);
        let priced = |estimate: Option<f64>| {
            let mut agg = Aggregator::new(StatsFilter::default());
            let some = match cost.clone() {
                Record::Attempt(attempt) => Record::Attempt(Attempt {
                    cost_usd_estimate: estimate,
                    ..attempt
                }),
                other => other,
            };
            read(&mut agg, "s1", &[some], &mut Vec::new());
            agg.finish(NOW).summary
        };

        let estimated = priced(Some(0.003));
        assert_eq!(estimated.estimated, 1);
        assert_eq!((estimated.priced, estimated.unpriced), (0, 0));
        assert_eq!(estimated.cost.as_deref(), Some("$0.003"));

        // With no rates to fall back on a zero is no price at all, and the
        // total says nothing rather than `$0.00`.
        let unpriced = priced(None);
        assert_eq!(unpriced.unpriced, 1);
        assert_eq!(unpriced.cost, None);
        assert_eq!(unpriced.cost_usd, 0.0);
    }

    #[test]
    fn a_price_nobody_reported_leaves_the_total_a_floor() {
        let report = report_of(&[
            attempt(Some(usage(1000, 0, 0, Some(0.5))), NOW),
            // A connection that never became a response: spent, never counted.
            attempt(None, NOW + 1),
            // Nothing spent and nothing charged is the provider's own `$0.00`.
            attempt(
                Some(Usage {
                    completion_tokens: 0,
                    ..usage(0, 0, 0, Some(0.0))
                }),
                NOW + 2,
            ),
        ]);
        let s = &report.summary;

        assert_eq!((s.priced, s.estimated, s.unpriced), (2, 0, 1));
        assert_eq!(s.priced + s.estimated + s.unpriced, s.attempts);
        assert_eq!(s.cost.as_deref(), Some("≥ $0.50"));
        assert!(render_text(&report, 80).contains("≥ $0.50"));
    }

    #[test]
    fn savings_are_not_booked_where_nothing_was_priced() {
        // The prompt was never priced, so what its cache saved is unknown
        // too: the estimate of a cold prompt on its own is no saving.
        let mut agg = Aggregator::new(StatsFilter::default());
        let unpriced = match attempt(None, NOW) {
            Record::Attempt(attempt) => Record::Attempt(Attempt {
                cold_usd_estimate: Some(5.0),
                ..attempt
            }),
            other => other,
        };
        read(&mut agg, "s1", &[unpriced], &mut Vec::new());
        let report = agg.finish(NOW);
        assert_eq!(report.summary.unpriced, 1);
        assert_eq!(report.summary.cache_saved_usd, 0.0);
        assert_eq!(report.summary.cache_saved, None);
    }

    #[test]
    fn a_frame_from_an_older_version_still_names_its_model() {
        // v29 wrote `effort` in its frames, which `deny_unknown_fields`
        // refuses: the frame was dropped and its whole session read as
        // `unknown`. Stats reads the frame tolerantly instead.
        let old = concat!(
            r#"{"type":"frame","endpoint":"https://opencode.ai/zen/go/v1/chat/completions","#,
            r#""wire":"chat_completions","model":"deepseek-v4.1-flash","effort":"max","#,
            r#""max_tokens":null,"instructions":"","tools":[]}"#
        );
        let mut agg = Aggregator::new(StatsFilter::default());
        let mut rows = Vec::new();
        {
            let mut cursor = agg.session("s1".into());
            let mut emit = |row: &AttemptRow| rows.push(row.clone());
            let attempt =
                serde_json::to_string(&attempt(Some(usage(1000, 0, 0, Some(0.25))), NOW)).unwrap();

            cursor.line(old, &mut emit);
            cursor.line(&attempt, &mut emit);
        }

        let report = agg.finish(NOW);
        assert_eq!(report.skipped_lines, 0);
        assert_eq!(rows[0].model, "deepseek-v4.1-flash");
        assert_eq!(rows[0].provider, "opencode.ai");
        assert_eq!(rows[0].wire, "chat_completions");
        assert_eq!(report.buckets[0].key, "deepseek-v4.1-flash");
    }

    #[test]
    fn a_line_no_reader_takes_is_counted() {
        let mut agg = Aggregator::new(StatsFilter::default());
        let mut rows = Vec::new();
        {
            let mut cursor = agg.session("s1".into());
            let mut emit = |row: &AttemptRow| rows.push(row.clone());

            for line in [
                "{ not json",
                // A frame missing what names it is no frame either.
                r#"{"type":"frame","model":"m"}"#,
                // A grant at a version this build cannot read holds nothing
                // these counts take: its loss is no loss, and it is not
                // counted.
                r#"{"type":"grant","tree":{"running":32}}"#,
            ] {
                cursor.line(line, &mut emit);
            }
        }

        let report = agg.finish(NOW);
        assert_eq!(report.skipped_lines, 2);
        assert_eq!(report.all_time_attempts, 0);
        // What was lost is said, not merely dropped.
        assert!(render_text(&report, 80).contains("no attempts match"));
    }

    #[test]
    fn a_purpose_view_leaves_tool_calls_out() {
        // A tool call has no purpose, so a view of one purpose does not count
        // it: a zero there would read as a session that called no tools.
        let tool = concat!(
            r#"{"type":"message","message":{"role":"tool","tool_call_id":"a","#,
            r#""content":"out","result":{"status":"exited"}}}"#
        );
        let counts = |purpose: Option<Purpose>| {
            let mut agg = Aggregator::new(StatsFilter {
                purpose,
                ..StatsFilter::default()
            });
            let mut emit = |_: &AttemptRow| {};
            let mut cursor = agg.session("s1".into());

            cursor.line(tool, &mut emit);
            let attempt =
                serde_json::to_string(&attempt(Some(usage(1000, 0, 0, Some(0.25))), NOW)).unwrap();
            cursor.line(&attempt, &mut emit);
            drop(cursor);
            let report = agg.finish(NOW);
            let page = render_text(&report, 80);

            (report.summary.tool_calls, page.clone())
        };

        let (all, page) = counts(None);
        assert_eq!(all, 1);
        assert!(page.contains("tools"), "{page}");

        let (reply, page) = counts(Some(Purpose::Reply));
        assert_eq!(reply, 0);
        assert!(!page.contains("tools"), "{page}");
    }

    #[test]
    fn attempts_and_requests_are_counted_apart() {
        let retried = |times: u32| match attempt(Some(usage(1000, 0, 0, Some(0.25))), NOW) {
            Record::Attempt(attempt) => Record::Attempt(Attempt {
                attempt: times,
                ..attempt
            }),
            other => other,
        };
        let report = report_of(&[retried(1), retried(2), retried(1)]);
        let s = &report.summary;

        // Three exchanges with the model, two requests: the retry is the
        // same request asked twice.
        assert_eq!((s.attempts, s.retried_attempts, s.requests), (3, 1, 2));
        let page = render_text(&report, 80);
        assert!(page.contains("attempts  3  3 ok"), "{page}");
        assert!(page.contains("(2 requests)"), "{page}");
    }

    #[test]
    fn each_purpose_is_counted_and_cache_writes_split_by_ttl() {
        let summary = match attempt(Some(usage(1000, 0, 0, Some(0.25))), NOW) {
            Record::Attempt(attempt) => Record::Attempt(Attempt {
                purpose: Purpose::Summary,
                ..attempt
            }),
            other => other,
        };
        let warm = match attempt(Some(usage(1000, 0, 0, Some(0.25))), NOW) {
            Record::Attempt(attempt) => Record::Attempt(Attempt {
                purpose: Purpose::Warm,
                ..attempt
            }),
            other => other,
        };
        let written = attempt(
            Some(Usage {
                cache_write_1h_tokens: Some(400),
                ..usage(1000, 0, 500, Some(0.25))
            }),
            NOW,
        );
        let report = report_of(&[
            attempt(Some(usage(1000, 0, 0, Some(0.25))), NOW),
            summary,
            warm,
            written,
        ]);
        let s = &report.summary;

        assert_eq!(
            (s.reply_attempts, s.summary_attempts, s.warm_attempts),
            (2, 1, 1)
        );
        // Writes kept for an hour are the dearer ones, and the rest are five
        // minutes': the total is their sum, never their double count.
        let writes = (s.cache_write_tokens, s.cache_write_1h_tokens);
        assert_eq!(writes, (500, 400));
        assert_eq!(s.cache_write_5m_tokens, 100);

        let page = render_text(&report, 80);
        assert!(page.contains("1h 400"), "{page}");
        assert!(page.contains("5m 100"), "{page}");
        assert!(page.contains("reply 2 · summary 1 · warm 1"), "{page}");
    }

    #[test]
    fn only_a_prefix_that_should_have_been_warm_is_a_miss() {
        // (first prompt, its write, second prompt, its read, its write, gap)
        let cases = [
            // The provider held 40K and read nothing of it back: lost.
            (40_000, 40_000, 41_000, 0, 41_000, 60_000, 1),
            // Below the shortest prefix a provider caches at all.
            (1_000, 1_000, 1_200, 0, 1_200, 60_000, 0),
            // Most of the prefix came back from the cache.
            (40_000, 40_000, 41_000, 39_000, 2_000, 60_000, 0),
            // Longer ago than the longest TTL lh can buy: expired, not lost.
            (40_000, 40_000, 41_000, 0, 41_000, 2 * MS_PER_HOUR, 0),
            // A compaction rewrote the context: the prefix changed by design.
            (40_000, 40_000, 10_000, 0, 10_000, 60_000, 0),
            // Most of the prompt was neither read nor written: a partial
            // write of the tail, not the prefix again.
            (40_000, 40_000, 41_000, 0, 20_000, 60_000, 0),
        ];

        for (first, first_write, second, read, write, gap, expected) in cases {
            let records = [
                attempt(Some(usage(first, 0, first_write, Some(0.5))), NOW),
                attempt(Some(usage(second, read, write, Some(0.5))), NOW + gap),
            ];
            // A minute and a half after the last of them, so the age it
            // reports is the one this test made.
            let age = 90_000;
            let report = report_of_at(&records, NOW + gap + age);
            let s = &report.summary;
            let case = (first, second, read, write, gap);

            assert_eq!(s.cache_misses, expected, "{case:?}");
            assert_eq!(s.recached_tokens, expected * write, "{case:?}");
            // No miss has no age: nothing is older than nothing.
            let oldest = (expected > 0).then_some(age);
            assert_eq!(s.last_miss_age_ms, oldest, "{case:?}");
        }
    }

    #[test]
    fn a_miss_is_the_sessions_and_not_the_filters() {
        // The view picks the second attempt alone; the prefix it wrote was
        // the first one's, and the miss is still the session's fact.
        let mut agg = Aggregator::new(StatsFilter {
            since_ms: Some(NOW + 1),
            ..StatsFilter::default()
        });
        read(
            &mut agg,
            "s1",
            &[
                attempt(Some(usage(40_000, 0, 40_000, Some(0.5))), NOW),
                attempt(Some(usage(41_000, 0, 41_000, Some(0.5))), NOW + 60_000),
            ],
            &mut Vec::new(),
        );

        let report = agg.finish(NOW + 60_000);
        assert_eq!(report.summary.attempts, 1);
        assert_eq!(report.summary.cache_misses, 1);
        assert_eq!(report.summary.last_miss_age_ms, Some(0));
    }

    #[test]
    fn money_is_written_as_dollars_writes_it() {
        // Four decimals wrote a fraction of a cent as one, and a four-figure
        // spend with two digits it never had. `dollars` writes both.
        let mut agg = Aggregator::new(StatsFilter::default());
        read(
            &mut agg,
            "s1",
            &[
                frame("fractional"),
                attempt(Some(usage(1_000, 0, 0, Some(0.005832))), NOW),
            ],
            &mut Vec::new(),
        );
        read(
            &mut agg,
            "s2",
            &[
                frame("four-figures"),
                attempt(Some(usage(1_000, 0, 0, Some(1_234.5))), NOW),
            ],
            &mut Vec::new(),
        );
        let page = render_text(&agg.finish(NOW), 200);

        assert!(page.contains("$1234.50"), "{page}");
        assert!(!page.contains("$1234.5000"), "{page}");
        assert!(
            page.contains("$0.01\n") || page.contains("$0.01 "),
            "{page}"
        );
        assert!(!page.contains("$0.0058"), "{page}");
    }

    /// Renders a report of two buckets, wide enough that its columns matter.
    fn wide() -> StatsReport {
        let records = [
            frame("claude-sonnet-4-5-with-a-long-name"),
            attempt(Some(usage(1_000_000, 900_000, 0, Some(1234.5))), NOW),
            frame("qwen4"),
            attempt(Some(usage(2000, 0, 0, Some(0.25))), NOW),
        ];
        report_of(&records)
    }

    /// The table alone: its heading, its rule, and its rows.
    fn table_of(page: &str) -> Vec<&str> {
        let at = page
            .lines()
            .position(|line| line.starts_with("model"))
            .expect("a table");

        page.lines().skip(at).collect()
    }

    fn head_of(page: &str) -> String {
        table_of(page)[0].to_owned()
    }

    #[test]
    fn the_rule_is_exactly_as_wide_as_the_header() {
        let page = render_text(&wide(), 300);
        let lines: Vec<&str> = page.lines().collect();
        let at = lines.iter().position(|l| l.starts_with("model")).unwrap();
        let rule = lines[at + 1];

        assert!(rule.chars().all(|ch| ch == '-'), "{rule}");
        assert_eq!(rule.len(), lines[at].chars().count());
        assert!(lines[at].contains("dec t/s"), "{page}");
        assert!(lines[at].contains("cache"), "{page}");
        // A cost of four figures keeps its column, and its `≥`.
        assert!(page.contains("$1234.50"), "{page}");
        assert!(
            lines[at..]
                .iter()
                .all(|l| l.chars().count() <= lines[at].chars().count()),
            "{page}"
        );
    }

    #[test]
    fn a_narrow_page_drops_the_speed_then_the_cache() {
        let widest = head_of(&render_text(&wide(), 300)).chars().count();
        assert!(widest > 80, "{widest}");

        // One column short of the full table: the speed goes first, and what
        // is left fits where the whole table did not.
        let narrow = render_text(&wide(), widest - 1);
        assert!(!head_of(&narrow).contains("dec t/s"), "{narrow}");
        assert!(head_of(&narrow).contains("cache"), "{narrow}");
        assert!(table_of(&narrow).iter().all(|l| l.chars().count() < widest));

        // Narrower than that, and the cache share goes too.
        let width = head_of(&narrow).chars().count();
        let narrowest = render_text(&wide(), width - 1);
        assert!(!head_of(&narrowest).contains("cache"), "{narrowest}");
        assert!(head_of(&narrowest).contains("ttft50"), "{narrowest}");
        assert!(
            table_of(&narrowest)
                .iter()
                .all(|l| l.chars().count() < width)
        );
    }

    #[test]
    fn an_empty_report_is_one_line() {
        let mut agg = Aggregator::new(StatsFilter {
            purpose: Some(Purpose::Summary),
            ..StatsFilter::default()
        });
        read(
            &mut agg,
            "s1",
            &[attempt(Some(usage(1000, 0, 0, Some(0.25))), NOW)],
            &mut Vec::new(),
        );

        let report = agg.finish(NOW);
        assert_eq!(report.summary.attempts, 0);
        assert_eq!(report.all_time_attempts, 1);
        assert_eq!(
            render_text(&report, 80),
            "no attempts match (1 in all time)\n"
        );
    }

    #[test]
    fn every_surface_reads_the_scope_the_report_was_asked_for() {
        let mut agg = Aggregator::new(StatsFilter {
            range: Some("30d".into()),
            group_by: GroupBy::Provider,
            ..StatsFilter::default()
        });
        read(
            &mut agg,
            "s1",
            &[attempt(Some(usage(1000, 0, 0, Some(0.25))), NOW)],
            &mut Vec::new(),
        );
        let report = agg.finish(NOW);

        assert_eq!(report.scope(), "30d");
        let page = render_text(&report, 80);
        assert!(page.starts_with("usage · 30d"), "{page}");
        assert!(page.contains("provider"), "{page}");
    }
}
