//! Pure, portable usage, cost, cache, latency, and speed analytics over session logs.
//!
//! Feeds CLI (`lh stats`), `lh serve` (`GET /api/stats`), and TUI (`/stats`)
//! from one shared aggregation core without duplicating math or I/O.
use crate::record::Record;
use lh_core::{
    conversation::{End, Message},
    model::{CacheTtl, Wire},
    record::Purpose,
    time::{Day, Stretch, Wall},
    url::Url,
    usage::{Billing, Billings, Price, dollars, price},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const MS_PER_HOUR: u64 = 3_600_000;
const MS_PER_DAY: u64 = 86_400_000;
/// The shortest prefix a provider caches: below it a miss costs nothing.
const CACHE_MISS_MIN_TOKENS: u64 = 1_024;
/// The widest a bucket key may be in the table.
const KEY_MAX: usize = 36;
/// How narrow a key column may be cut before the page is simply too narrow:
/// three characters and the mark that says a name was cut.
const KEY_MIN: usize = 4;
/// Where a wrapped summary line begins: under its own body, past the label.
const HANGING: usize = 12;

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
    pub since_ms: Option<Wall>,
    pub until_ms: Option<Wall>,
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

/// One normalized request attempt, suitable for `--jsonl` export or aggregation.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AttemptRow {
    pub session_id: String,
    pub timestamp_ms: Wall,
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
    /// Which request of its session this attempt belongs to: a retry is the
    /// same request, and so shares its number.
    pub request: u64,
    /// How the provider bills, where the configuration still names it: a plan
    /// is not billed per token, and its dollars are none at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billing: Option<Billing>,
    /// What the attempt cost in the class below, and zero where that class
    /// has no amount.
    pub cost_usd: f64,
    pub cold_usd: f64,
    /// Which class its price fell in: the provider's own, an exact zero, a
    /// local rate's, or nobody's.
    pub price: Price,
    /// A prefix an earlier attempt had already sent was written again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cache_miss: bool,
}

/// Aggregated metrics for either the overall summary or one grouped bucket.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct StatsBucket {
    pub key: String,
    /// Logs with an attempt in this bucket.
    pub logs: u64,
    /// Every exchange with the model, a retry counted again.
    pub attempts: u64,
    pub ok_attempts: u64,
    pub failed_attempts: u64,
    pub retried_attempts: u64,
    /// The requests those attempts answer: a retry is the same request, and
    /// a request counted here is one whose retry the view admits, even when
    /// its first attempt was filtered out.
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
    /// The spend of every attempt the provider priced, its exact zeroes
    /// included: never an estimate.
    pub cost_usd: f64,
    /// The spend the local rates gave where nobody priced the attempt, which
    /// is never folded into `cost_usd`.
    pub estimated_usd: f64,
    /// `cost_usd` as `dollars` writes it, or nothing where nobody priced an
    /// attempt: the one form every surface shows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<String>,
    /// `estimated_usd` as `dollars` writes it, or nothing where no attempt
    /// needed an estimate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_cost: Option<String>,
    /// What the cache saved on attempts a provider priced, against sending
    /// the prefix cold at local rates.
    pub cache_saved_usd: f64,
    /// That saving as `dollars` writes it, absent where nothing was saved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_saved: Option<String>,
    /// What it saved on attempts nobody priced: both sides of that one are a
    /// local rate's, so it is an estimate and is never added to the line
    /// above.
    #[serde(default)]
    pub estimated_cache_saved_usd: f64,
    /// That estimate as `dollars` writes it, absent where there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cache_saved: Option<String>,
    /// How many attempts fell in each class, so the four add up to the
    /// attempts priced here: the provider's own price, its exact zero, a
    /// local rate's, or nobody's.
    pub reported: u64,
    pub included: u64,
    pub estimated: u64,
    pub unknown: u64,
    /// Attempts on a plan: not billed per token, so they are counted apart
    /// and left out of every dollar figure, and of every saving.
    pub plan_attempts: u64,
    pub plan_tokens: u64,
    /// Attempts whose provider the configuration no longer names: whether
    /// they bill per token is unknown, so their dollars may be a plan's.
    pub unmapped: u64,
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
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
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
    requests: u64,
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
    last_miss_end_ms: Wall,
    recached_tokens: u64,
    reported: u64,
    included: u64,
    estimated: u64,
    unknown: u64,
    plan_attempts: u64,
    plan_tokens: u64,
    unmapped: u64,
    cost_usd: f64,
    estimated_usd: f64,
    cache_saved_usd: f64,
    estimated_cache_saved_usd: f64,
    /// The last request group counted, so a group is counted once.
    last_request: Option<(String, u64)>,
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
        // A request group is counted where it is first seen in this bucket:
        // attempts arrive in log order, one session after another, so the
        // group a row names differs from the one before it exactly when a new
        // request begins.
        let group = (row.session_id.clone(), row.request);

        if self.last_request.as_ref() != Some(&group) {
            self.requests += 1;
            self.last_request = Some(group);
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
        match row.billing {
            Some(Billing::Plan) => {
                // Not billed per token: no dollars here at all, and no saving
                // either, since neither side of one is a price. Its price is
                // the exact nothing the plan charges, so the four classes
                // still add up to the attempts counted beside them.
                self.included += 1;
                self.plan_attempts += 1;
                self.plan_tokens = self
                    .plan_tokens
                    .saturating_add(row.prompt_tokens.saturating_add(row.completion_tokens));
            }
            Some(Billing::Metered) => self.add_price(row),
            // Nobody said how this provider bills, so its dollars may be a
            // plan's: they are counted, and the report says how many.
            None => {
                self.unmapped += 1;
                self.add_price(row);
            }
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

    /// One attempt's price, in its class. Savings are the difference between
    /// the prompt sent cold and what it cost, and they are booked in the
    /// class the attempt is in: one nobody priced has neither side, and one
    /// a local rate priced saves a local rate's money.
    fn add_price(&mut self, row: &AttemptRow) {
        match row.price {
            Price::Reported => {
                self.reported += 1;
                self.cost_usd += row.cost_usd;
            }
            Price::Included => {
                self.included += 1;
                self.cost_usd += row.cost_usd;
            }
            Price::Estimated => {
                self.estimated += 1;
                self.estimated_usd += row.cost_usd;
            }
            Price::Unknown => self.unknown += 1,
        }
        if row.cold_usd <= row.cost_usd {
            return;
        }
        let saved = row.cold_usd - row.cost_usd;

        match row.price {
            Price::Reported | Price::Included => self.cache_saved_usd += saved,
            Price::Estimated => self.estimated_cache_saved_usd += saved,
            Price::Unknown => {}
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
        now: Wall,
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

        // A plan is not priced at all, so its exact zero is no dollar: the
        // column says `plan` where nothing else in the row has a price.
        let priced = self.reported + self.included - self.plan_attempts;
        let cost = (priced > 0).then(|| dollars(self.cost_usd));
        let estimated_cost = (self.estimated > 0).then(|| dollars(self.estimated_usd));
        let cache_saved = (self.cache_saved_usd > 0.0).then(|| dollars(self.cache_saved_usd));
        let estimated_cache_saved =
            (self.estimated_cache_saved_usd > 0.0).then(|| dollars(self.estimated_cache_saved_usd));

        StatsBucket {
            key,
            logs: self.logs.len() as u64,
            attempts: self.attempts,
            ok_attempts: self.ok_attempts,
            failed_attempts: self.failed_attempts,
            retried_attempts: self.retried_attempts,
            requests: self.requests,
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
            last_miss_age_ms: (self.cache_misses > 0).then(|| now.since(self.last_miss_end_ms)),
            recached_tokens: self.recached_tokens,
            cost_usd: self.cost_usd,
            estimated_usd: self.estimated_usd,
            cost,
            estimated_cost,
            cache_saved_usd: self.cache_saved_usd,
            cache_saved,
            estimated_cache_saved_usd: self.estimated_cache_saved_usd,
            estimated_cache_saved,
            reported: self.reported,
            included: self.included,
            estimated: self.estimated,
            unknown: self.unknown,
            plan_attempts: self.plan_attempts,
            plan_tokens: self.plan_tokens,
            unmapped: self.unmapped,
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

/// The prefix this session last sent, when it did, and how long the provider
/// was asked to keep it: what a later attempt expects to still be warm.
#[derive(Clone, Copy, Debug)]
struct Warm {
    tokens: u64,
    ended: Wall,
    ttl: Option<CacheTtl>,
}

impl Warm {
    /// How long this prefix may have gone unwatched and still be there. A
    /// provider keeps a prompt for five minutes unless it was asked to keep
    /// it an hour, and one that said nothing is taken at the shorter word.
    fn kept_ms(&self) -> u64 {
        match self.ttl {
            Some(CacheTtl::OneHour) => MS_PER_HOUR,
            Some(CacheTtl::FiveMinutes) | None => MS_PER_HOUR / 12,
        }
    }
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
    created_ms: Wall,
    last_ms: Wall,
    profile: String,
    model: String,
    provider: String,
    wire: String,
    endpoint: String,
    /// How this frame's provider bills, where the configuration names it.
    billing: Option<Billing>,
    /// The TTL the frame asks the provider to keep a prompt for.
    ttl: Option<CacheTtl>,
    warm: Option<Warm>,
    /// The number of the last request this session began, and of the attempt
    /// that last joined one.
    request: u64,
    last_call: Option<(Purpose, u32)>,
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
        // Another model or another provider is another cache: the prefix this
        // session warmed is not the one this frame sends.
        let moved = self.model != model || self.endpoint != endpoint;

        if moved {
            self.warm = None;
        }
        self.model = model.to_owned();
        self.endpoint = endpoint.to_owned();
        self.provider = provider_name(endpoint);
        self.wire = wire.as_str().to_owned();
        self.billing = self.agg.billings.of(endpoint, model);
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
    /// Whether this attempt wrote a prefix the last one had already sent, and
    /// what it leaves for the next attempt to expect warm.
    ///
    /// A miss needs all of: a prefix of at least `CACHE_MISS_MIN_TOKENS`
    /// already sent by this session; an end for both exchanges; the second
    /// inside the window the first one bought (an hour where the provider was
    /// asked to keep it that long, five minutes otherwise); a prompt no
    /// shorter than that prefix, so it still begins with it; under a tenth of
    /// it read back; and most of the prompt written again. A context a
    /// compaction or a rewind rewrote is shorter than the prefix it replaced,
    /// and is no miss: it becomes the prefix the next attempt is measured
    /// against.
    fn missed(
        &mut self,
        prompt: u64,
        read: u64,
        write: u64,
        ended: Option<Wall>,
        ttl: Option<CacheTtl>,
    ) -> bool {
        // An attempt that does not say when it ended measures nothing.
        let Some(ended) = ended else {
            return false;
        };
        let miss = self.warm.is_some_and(|warm| {
            warm.tokens >= CACHE_MISS_MIN_TOKENS
                && ended.since(warm.ended) <= warm.kept_ms()
                && prompt >= warm.tokens
                && read.saturating_mul(10) < warm.tokens
                && write.saturating_mul(2) >= prompt
        });

        // Whatever it sent is the prefix that stands now, longer or shorter:
        // a rewritten context replaced what was warm, and is what the next
        // attempt begins with.
        self.warm = Some(Warm {
            tokens: prompt,
            ended,
            ttl,
        });
        miss
    }

    pub fn record(&mut self, record: &Record, emit: &mut dyn FnMut(&AttemptRow)) {
        match record {
            Record::Session(header) => {
                self.created_ms = header.created_ms;
                self.last_ms = header.created_ms;
            }
            Record::Frame(frame) => {
                self.ttl = frame.cache_ttl;
                self.frame(&frame.model, &frame.endpoint, frame.wire);
            }
            Record::Settings(settings) => {
                if !settings.profile.is_empty() {
                    self.profile.clone_from(&settings.profile);
                }
            }
            Record::Started { at_ms, .. } => {
                if at_ms.millis() > 0 {
                    self.last_ms = *at_ms;
                }
            }
            Record::Message { message, .. } => {
                let Message::Tool(tool) = &**message else {
                    return;
                };
                // A purpose is a request's, and a tool call is none: a view
                // that picks one leaves tools out rather than count them
                // under it.
                if self.agg.filter.purpose.is_some() {
                    return;
                }
                let ts = tool.result.started_ms.unwrap_or(self.last_ms);
                if self
                    .agg
                    .matches_base(ts, &self.model, &self.provider, &self.profile)
                {
                    let failed = !matches!(tool.result.end, End::Exited { .. });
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
            Record::Attempt(attempt) => {
                let ts = attempt.ended_unix_ms.unwrap_or(self.last_ms);
                self.last_ms = ts;
                let usage = attempt.usage;
                let prompt_tokens = usage.map_or(0, |u| u.prompt_tokens);
                let cached_tokens = usage.and_then(|u| u.cached_tokens).unwrap_or(0);
                let cache_write_tokens = usage.and_then(|u| u.cache_write_tokens).unwrap_or(0);
                let cache_write_1h_tokens =
                    usage.and_then(|u| u.cache_write_1h_tokens).unwrap_or(0);
                let completion_tokens = usage.map_or(0, |u| u.completion_tokens);
                let reasoning_tokens = usage.and_then(|u| u.reasoning_tokens).unwrap_or(0);
                // The window is what the provider was asked to keep this
                // prompt for: its own report of an hour's writes, else the
                // frame's word.
                let ttl = match cache_write_1h_tokens > 0 {
                    true => Some(CacheTtl::OneHour),
                    false => match cache_write_tokens > cache_write_1h_tokens {
                        true => Some(CacheTtl::FiveMinutes),
                        false => self.ttl,
                    },
                };
                let (price, cost_usd) = match self.billing {
                    // A plan is billed nothing by the token, whatever its
                    // provider says a request cost.
                    Some(Billing::Plan) => (Price::Included, 0.0),
                    _ => price(
                        usage,
                        attempt.cost_usd_estimate,
                        self.billing.unwrap_or_default(),
                    ),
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
                    ttl,
                );
                // A request group is the run of attempts one request was
                // asked by: a retry continues the run, a first attempt or a
                // number that does not follow begins another.
                let continues = matches!(self.last_call, Some((purpose, number))
                    if purpose == attempt.purpose && attempt.attempt == number + 1);
                if !continues {
                    self.request += 1;
                }
                self.last_call = Some((attempt.purpose, attempt.attempt));
                if !self.agg.matches_attempt(
                    ts,
                    &self.model,
                    &self.provider,
                    &self.profile,
                    attempt.purpose,
                ) {
                    return;
                }

                let ttft_ms = attempt.output_ms.map(Stretch::first);
                let answer_ttft_ms = attempt.answer_ms.map(Stretch::first);

                let encode_rate = attempt
                    .timings
                    .and_then(|t| t.encode)
                    .map(|r| (r.tokens, r.ms));
                let decode_rate = attempt
                    .timings
                    .and_then(|t| t.decode)
                    .map(|r| (r.tokens, r.ms))
                    .or_else(|| {
                        let span = attempt.output_ms?.ms();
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
                    request: self.request,
                    billing: self.billing,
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
    /// What the configuration says of how each provider bills, read by the
    /// endpoint and model id a frame names.
    billings: Billings,
    logs_scanned: u64,
    skipped_lines: u64,
    all_time_attempts: u64,
    summary: Accumulator,
    buckets: BTreeMap<String, Accumulator>,
}

impl Aggregator {
    pub fn new(filter: StatsFilter, billings: Billings) -> Self {
        Self {
            filter,
            billings,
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
            created_ms: Wall::default(),
            last_ms: Wall::default(),
            profile: "default".into(),
            model: "unknown".into(),
            provider: "unknown".into(),
            wire: "unknown".into(),
            endpoint: String::new(),
            billing: None,
            ttl: None,
            warm: None,
            request: 0,
            last_call: None,
        }
    }

    fn matches_base(&self, ts: Wall, model: &str, provider: &str, profile: &str) -> bool {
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
        ts: Wall,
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

    /// The report, with ages counted back from `now`: the aggregator holds
    /// no clock of its own.
    pub fn finish(self, now: Wall) -> StatsReport {
        let total_cost = self.summary.cost_usd;
        let total_tokens = self
            .summary
            .prompt_tokens
            .saturating_add(self.summary.completion_tokens);
        let group_by = self.filter.group_by;
        let summary = self
            .summary
            .finish("total".into(), now, total_cost, total_tokens);
        let mut buckets: Vec<StatsBucket> = self
            .buckets
            .into_iter()
            .map(|(k, acc)| acc.finish(k, now, total_cost, total_tokens))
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
    Url::parse(endpoint).map_or_else(|_| endpoint.to_owned(), |url| url.host().to_owned())
}

fn bucket_key(group_by: GroupBy, ts: Wall, model: &str, provider: &str, profile: &str) -> String {
    match group_by {
        GroupBy::Model => model.to_owned(),
        GroupBy::Provider => provider.to_owned(),
        GroupBy::Profile => profile.to_owned(),
        GroupBy::Day => format_day(ts),
        GroupBy::Week => format_week(ts),
        GroupBy::Month => format_month(ts),
    }
}

fn percentile(sorted: &[u64], pct: u64) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = ((sorted.len() - 1) as u64 * pct / 100) as usize;
    Some(sorted[idx])
}

/// The purpose an attempt is filtered by, as it is written.
pub fn parse_purpose(text: &str) -> std::result::Result<Purpose, String> {
    match text {
        "reply" => Ok(Purpose::Reply),
        "summary" => Ok(Purpose::Summary),
        "warm" => Ok(Purpose::Warm),
        other => Err(format!(
            "unknown purpose {other:?}; expected reply, summary, or warm"
        )),
    }
}

/// Parses `--since` / `--until` values: `YYYY-MM-DD`, `<N>d`, `<N>h`, or `all`.
/// `end_of_day` shifts bare `YYYY-MM-DD` dates to `23:59:59.999` UTC for `--until`.
pub fn parse_time_bound(text: &str, now: Wall, end_of_day: bool) -> Result<Option<Wall>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
        return Ok(None);
    }
    if let Some(days) = trimmed.strip_suffix('d')
        && let Ok(n) = days.parse::<u64>()
    {
        return Ok(Some(now.before(n.saturating_mul(MS_PER_DAY))));
    }
    if let Some(hours) = trimmed.strip_suffix('h')
        && let Ok(n) = hours.parse::<u64>()
    {
        return Ok(Some(now.before(n.saturating_mul(MS_PER_HOUR))));
    }
    if let Some(days) = parse_ymd(trimmed) {
        let base = (days as u64).saturating_mul(MS_PER_DAY);
        let ms = if end_of_day {
            base.saturating_add(MS_PER_DAY - 1)
        } else {
            base
        };
        return Ok(Some(Wall::from_millis(ms)));
    }
    Err(format!(
        "invalid time bound {text:?}; use YYYY-MM-DD, <N>d, <N>h, or all"
    ))
}

/// The days from 1970-01-01 to the day `YYYY-MM-DD` names, where it names
/// one of 1970 or later.
fn parse_ymd(s: &str) -> Option<i64> {
    let mut parts = s.split('-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || y < 1970 {
        return None;
    }

    Some(Day::new(y, m, d)?.epoch_days())
}

pub fn format_day(ts: Wall) -> String {
    ts.civil(0).day.to_string()
}

pub fn format_month(ts: Wall) -> String {
    let day = ts.civil(0).day;

    format!("{:04}-{:02}", day.year(), day.month())
}

pub fn format_week(ts: Wall) -> String {
    // Anchor to Monday of the UTC week (1970-01-01 was Thursday -> +3).
    let days = ts.civil(0).day.epoch_days();
    let dow = (days + 3).rem_euclid(7);

    Day::of_epoch(days - dow).to_string()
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
        cell: cost_cell,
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

        let head = cell_row(
            &clipped(report.group_by.label(), key_w),
            key_w,
            columns.iter().map(|c| (c.head.to_owned(), c.width)),
        );
        let rows = report
            .buckets
            .iter()
            .map(|b| {
                let key = clipped(&b.key, key_w);
                let cells = columns.iter().map(|c| ((c.cell)(b), c.width));
                cell_row(&key, key_w, cells)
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

/// What a bucket's money is, in its own cell: every priced response summed,
/// or `plan` where nothing bills by the token.
fn cost_cell(bucket: &StatsBucket) -> String {
    if bucket.cost.is_some() || bucket.estimated_cost.is_some() {
        return lh_core::usage::dollars(bucket.cost_usd + bucket.estimated_usd);
    }
    match bucket.plan_attempts > 0 {
        true => "plan".into(),
        false => "-".into(),
    }
}

/// A table row: its key padded to the key column, then each cell inside its
/// own.
fn cell_row(key: &str, key_w: usize, cells: impl Iterator<Item = (String, usize)>) -> String {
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
/// one row per fact, then a row per bucket. A summary row wraps under its own
/// label, and a table column that does not fit is dropped rather than wrapped:
/// no line ever breaks in two.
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
    let _ = writeln!(out, "{}", title(report, width));
    if report.skipped_lines > 0 {
        row(
            &mut out,
            "skipped",
            &[format!(
                "{} log lines could not be read",
                fmt_number(report.skipped_lines)
            )],
            width,
        );
    }
    if s.unmapped > 0 {
        // The log names an endpoint and a model, and the money it spent is
        // read against what today's file says that endpoint charges. One the
        // file no longer names is read as metered, which is only a guess: the
        // row says so, and how much of the spend rests on it.
        row(
            &mut out,
            "billing",
            &[format!(
                "{} whose provider the configuration no longer names: \
                 whether it bills by the token is unknown, and a plan's dollars \
                 would be fiction",
                plural(s.unmapped, "attempt", "attempts"),
            )],
            width,
        );
    }
    row(
        &mut out,
        "attempts",
        &[format!(
            "{} {} ok · {} failed · {} retried ({})",
            fmt_number(s.attempts),
            fmt_number(s.ok_attempts),
            fmt_number(s.failed_attempts),
            fmt_number(s.retried_attempts),
            plural(s.requests, "request", "requests"),
        )],
        width,
    );
    // A purpose and a tool call are counted of every attempt or of no view at
    // all: a view that picks one purpose holds neither, and a row of zeros
    // would read as a session that spent none.
    if report.purpose.is_none() {
        row(
            &mut out,
            "purpose",
            &[format!(
                "reply {} · summary {} · warm {}",
                fmt_number(s.reply_attempts),
                fmt_number(s.summary_attempts),
                fmt_number(s.warm_attempts),
            )],
            width,
        );
    }
    let mut written = vec![format!("write {}", fmt_count(s.cache_write_tokens))];
    if s.cache_write_1h_tokens > 0 {
        written.push(format!("1h {}", fmt_count(s.cache_write_1h_tokens)));
    }
    if s.cache_write_5m_tokens > 0 {
        written.push(format!("5m {}", fmt_count(s.cache_write_5m_tokens)));
    }
    row(
        &mut out,
        "tokens",
        &[format!(
            "{} in (read {} · {}) · out {}",
            fmt_count(s.total_tokens),
            fmt_count(s.prompt_tokens),
            written.join(" · "),
            fmt_count(s.completion_tokens),
        )],
        width,
    );
    row(&mut out, "cost", &money_parts(s), width);
    if s.plan_attempts > 0 {
        row(
            &mut out,
            "plan",
            &[format!(
                "{} · {} tokens (not billed per token)",
                plural(s.plan_attempts, "attempt", "attempts"),
                fmt_count(s.plan_tokens),
            )],
            width,
        );
    }
    let mut cache = Vec::new();
    let read = match s.prompt_tokens {
        0 => "-".to_owned(),
        _ => format!("{:.0}%", s.cache_hit_pct),
    };
    cache.push(format!("{read} read"));
    if s.cache_saved.is_some() || s.estimated_cache_saved.is_some() {
        cache.push(format!(
            "{} saved",
            lh_core::usage::dollars(s.cache_saved_usd + s.estimated_cache_saved_usd)
        ));
    }
    let misses = plural(s.cache_misses, "miss", "misses");
    cache.push(match s.last_miss_age_ms {
        Some(age) => format!(
            "{misses} (last {} ago, {} re-cached)",
            fmt_age(age),
            fmt_count(s.recached_tokens)
        ),
        None => misses,
    });
    row(&mut out, "cache", &cache, width);
    row(
        &mut out,
        "latency",
        &[format!(
            "ttft p50 {} / p95 {} · dec {} t/s",
            fmt_ms(s.ttft_p50_ms),
            fmt_ms(s.ttft_p95_ms),
            fmt_rate(s.avg_decode_tok_s),
        )],
        width,
    );
    if report.purpose.is_none() {
        row(
            &mut out,
            "tools",
            &[format!(
                "{} · {} failed",
                plural(s.tool_calls, "call", "calls"),
                fmt_number(s.tool_failures),
            )],
            width,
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
        .min(KEY_MAX);

    // The whole table, and then one column fewer at a time: the speed, then
    // the cache share, and then the key column itself, cut with `…` down to
    // what a name still reads as, until what is left fits the page.
    let (mut speed, mut cache) = (true, true);
    let mut key_w = key_w;
    let mut table = Table::build(report, key_w, speed, cache);
    while table.width() > width {
        if speed {
            speed = false;
        } else if cache {
            cache = false;
        } else if key_w > KEY_MIN {
            key_w -= 1;
        } else {
            break;
        }
        table = Table::build(report, key_w, speed, cache);
    }

    // Below the narrowest table the columns can make, the lines are cut: no
    // row runs past the page at any width.
    let _ = writeln!(out);
    let _ = writeln!(out, "{}", no_past(&table.head, width));
    let _ = writeln!(out, "{}", "-".repeat(table.width().min(width)));
    for line in &table.rows {
        let _ = writeln!(out, "{}", no_past(line, width));
    }
    out
}

/// The page's title, in the order its parts are given up as the page narrows:
/// the note that an estimate is a local rate's will not fit first, then the
/// scope is cut, and last the word `usage` is cut with it. No title runs past
/// the page.
fn title(report: &StatsReport, width: usize) -> String {
    let scope = report.scope();
    let whole = match report.summary.estimated > 0 {
        true => format!("usage · {scope} · local rates"),
        false => format!("usage · {scope}"),
    };
    if whole.chars().count() <= width {
        return whole;
    }
    let plain = format!("usage · {scope}");
    if plain.chars().count() <= width {
        return plain;
    }
    no_past(&plain, width)
}

/// One summary row: its label in the column, and its parts joined by `·`,
/// wrapped under the label where the page is too narrow for them. A piece too
/// long for a line of its own is cut inside a word and ends in `…`: no line
/// runs past `width`.
fn row(out: &mut String, label: &str, parts: &[String], width: usize) {
    use std::fmt::Write;
    let indent = " ".repeat(HANGING);
    let mut line = format!("  {label:<8}  ");
    let mut at = HANGING;
    let mut started = false;

    for (piece, begins) in wrap(parts, width, HANGING) {
        // A part begins with `·` where it follows another on the same line; a
        // part that was broken in two continues without one.
        let separator = usize::from(started && begins) * 3;
        let used = at + separator + piece.chars().count();

        if !started {
            line.push_str(&piece);
            at = used;
            started = true;
        } else if used <= width {
            if begins {
                line.push_str(" · ");
            }
            line.push_str(&piece);
            at = used;
        } else {
            let _ = writeln!(out, "{}", no_past(&line, width));
            line = format!("{indent}{piece}");
            at = HANGING + piece.chars().count();
        }
    }
    let _ = writeln!(out, "{}", no_past(&line, width));
}

/// The parts of a row, each one piece that may sit on a line of its own: a
/// part that would not fit beside what it follows begins the next line, and
/// one longer than a whole line is broken at a word boundary and goes on
/// under itself. The flag says whether a piece begins a part.
fn wrap(parts: &[String], width: usize, hanging: usize) -> Vec<(String, bool)> {
    let room = width.saturating_sub(hanging);
    parts
        .iter()
        .flat_map(|part| {
            wrapped_to(part, room)
                .into_iter()
                .enumerate()
                .map(|(index, piece)| (piece, index == 0))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// `text` broken into lines of at most `width` columns at word boundaries,
/// and inside a word where none fits on a line of its own. Text that had to
/// be cut is marked with `…`, so a half is never read as the whole.
fn wrapped_to(text: &str, width: usize) -> Vec<String> {
    if text.chars().count() <= width {
        return vec![text.to_owned()];
    }
    let mut lines = Vec::new();
    let mut line = String::new();

    for word in text.split(' ').filter(|word| !word.is_empty()) {
        let joined = line.chars().count() + usize::from(!line.is_empty()) + word.chars().count();
        if joined <= width {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
            continue;
        }
        if !line.is_empty() {
            lines.push(std::mem::take(&mut line));
        }
        if word.chars().count() <= width {
            line.push_str(word);
        } else {
            lines.push(format!(
                "{}…",
                lh_core::text::prefix(word, width.saturating_sub(1))
            ));
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// `text` on one line of no more than `width` columns, cut and marked with
/// `…` where the page leaves no room for the whole of it.
fn no_past(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }
    format!("{}…", lh_core::text::prefix(text, width.saturating_sub(1)))
}

/// The money of a bucket in parts: every priced response summed, and how
/// many attempts nobody priced.
fn money_parts(bucket: &StatsBucket) -> Vec<String> {
    let mut parts = Vec::new();
    if bucket.cost.is_some() || bucket.estimated_cost.is_some() {
        parts.push(lh_core::usage::dollars(
            bucket.cost_usd + bucket.estimated_usd,
        ));
    } else {
        match bucket.plan_attempts > 0 {
            true => parts.push("plan".into()),
            false => parts.push("-".into()),
        }
    }
    if bucket.unknown > 0 {
        parts.push(format!("{} unknown", fmt_number(bucket.unknown)));
    }
    parts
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

/// A measured length of time: milliseconds under a second, tenths and
/// hundredths of one above it, and past a minute the two largest units,
/// where a tenth is noise: `1m 02s`, never `62.5s`. What is left over is cut
/// rather than rounded, as a turn's own time is: no figure reads as the second
/// it has not reached.
pub fn fmt_ms(ms: Option<u64>) -> String {
    match ms {
        None => "-".into(),
        Some(ms) if ms >= 60_000 => lh_core::time::span(ms / 1000, true),
        Some(ms) if ms >= 10_000 => format!("{}.{:01}s", ms / 1_000, (ms % 1_000) / 100),
        Some(ms) if ms >= 1_000 => format!("{}.{:02}s", ms / 1_000, (ms % 1_000) / 10),
        Some(ms) => format!("{ms}ms"),
    }
}

pub fn fmt_rate(rate: Option<f64>) -> String {
    match rate {
        None => "-".into(),
        Some(r) => format!("{r:.1}"),
    }
}

/// How long ago: `45s` and `6m` under an hour, and then the two largest units
/// there are, `3h 12m` and `2d 03h` — no figure where its parent would name
/// it, as a turn's own time is said.
pub fn fmt_age(ms: u64) -> String {
    let seconds = ms / 1000;

    match seconds {
        s if s < 60 => format!("{s}s"),
        s if s < 3_600 => format!("{}m", s / 60),
        s => lh_core::time::span(s, true),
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
        time::Stretch,
        usage::{Rate, Speed, Usage},
    };

    /// A clock the tests hold still: no test reads the wall.
    const NOW: u64 = 1_800_000_000_000;

    /// How long ago, in the two largest units past an hour, and one unit
    /// under it: a cache read three hours ago is `3h 12m`, never `192m`.
    #[test]
    fn an_age_past_an_hour_is_hours_and_minutes() {
        for (ms, text) in [
            (0, "0s"),
            (45_000, "45s"),
            (59_999, "59s"),
            (60_000, "1m"),
            (3_599_000, "59m"),
            (3_600_000, "1h 00m"),
            (3 * 3_600_000 + 12 * 60_000 + 30_000, "3h 12m"),
            (86_399_000, "23h 59m"),
            (86_400_000, "1d 00h"),
            (2 * 86_400_000 + 3 * 3_600_000 + 59 * 60_000, "2d 03h"),
        ] {
            assert_eq!(fmt_age(ms), text, "{ms} ms");
        }
    }

    /// A latency past a minute is minutes and seconds: whether a reply came
    /// is never a figure in the hundreds of seconds.
    #[test]
    fn a_measured_time_past_a_minute_is_minutes_and_seconds() {
        for (ms, text) in [
            (None, "-"),
            (Some(0), "0ms"),
            (Some(999), "999ms"),
            (Some(1_000), "1.00s"),
            (Some(1_500), "1.50s"),
            (Some(9_999), "9.99s"),
            (Some(10_000), "10.0s"),
            // A tenth short of a minute is no minute, and no 60 seconds.
            (Some(59_949), "59.9s"),
            (Some(59_999), "59.9s"),
            (Some(60_000), "1m 00s"),
            (Some(3_600_000), "1h 00m"),
            (Some(86_400_000), "1d 00h"),
        ] {
            assert_eq!(fmt_ms(ms), text, "{ms:?}");
        }
    }

    /// The endpoint the test frames name, and the provider it is of.
    const ENDPOINT: &str = "https://api.anthropic.com/v1/messages";

    fn frame_at(model: &str, endpoint: &str) -> Record {
        Record::Frame(Frame {
            endpoint: endpoint.into(),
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

    fn frame(model: &str) -> Record {
        frame_at(model, ENDPOINT)
    }

    /// A file that says how the provider at `endpoint` bills.
    fn billings(endpoint: &str, billing: Billing) -> Billings {
        let mut billings = Billings::default();

        billings.endpoint(endpoint, billing);
        billings
    }

    fn settings(profile: &str) -> Record {
        Record::Settings(Settings {
            name: None,
            profile: profile.into(),
            effort: None,
            shells: None,
            model: None,
            off: BTreeMap::new(),
            agent_descriptions: BTreeMap::new(),
            agent_model: None,
            agent_effort: None,
            agent_max: None,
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
            output_ms: Some(Stretch::at(200).through(900)),
            answer_ms: Some(Stretch::at(300).through(900)),
            usage,
            ended_unix_ms: Some(Wall::from_millis(ended_ms)),
            body_sha256: "0".repeat(16),
            ..Attempt::default()
        })
    }

    /// The same record with a field a test cares about.
    fn with(record: Record, change: impl FnOnce(&mut Attempt)) -> Record {
        match record {
            Record::Attempt(mut attempt) => {
                change(&mut attempt);
                Record::Attempt(attempt)
            }
            other => other,
        }
    }

    /// Reads `records` as the log of one session, line by line, as `lh stats`
    /// reads a log.
    fn read(agg: &mut Aggregator, id: &str, records: &[Record], rows: &mut Vec<AttemptRow>) {
        let mut cursor = agg.session(id.into());
        let mut emit = |row: &AttemptRow| rows.push(row.clone());

        for record in records {
            let line = serde_json::to_string(record).unwrap();

            cursor.line(&line, &mut emit);
        }
    }

    fn report_with(records: &[Record], billings: Billings) -> StatsReport {
        report_at(records, billings, NOW)
    }

    /// A report whose ages are counted back from `now`: the aggregator holds
    /// no clock, so a test holds it still.
    fn report_at(records: &[Record], billings: Billings, now: u64) -> StatsReport {
        let mut agg = Aggregator::new(StatsFilter::default(), billings);

        read(&mut agg, "s1", records, &mut Vec::new());
        agg.finish(Wall::from_millis(now))
    }

    fn report_of(records: &[Record]) -> StatsReport {
        report_with(records, billings(ENDPOINT, Billing::Metered))
    }

    #[test]
    fn a_time_bound_is_a_day_the_calendar_has_or_a_count_back_from_now() {
        let now = Wall::from_millis(10 * MS_PER_DAY);
        let bound = |text: &str, end| parse_time_bound(text, now, end);

        assert_eq!(bound("all", false), Ok(None));
        assert_eq!(bound("3d", false), Ok(Some(now.before(3 * MS_PER_DAY))));
        assert_eq!(bound("5h", false), Ok(Some(now.before(5 * MS_PER_HOUR))));

        let first = Wall::from_millis(MS_PER_DAY);
        assert_eq!(bound("1970-01-02", false), Ok(Some(first)));
        assert_eq!(
            bound("1970-01-02", true),
            Ok(Some(first.after(MS_PER_DAY - 1)))
        );

        // The week of a day begins on its Monday: 1970-01-01 was a Thursday.
        assert_eq!(format_week(first), "1969-12-29");
        assert_eq!(format_week(first.after(3 * MS_PER_DAY)), "1970-01-05");

        for no_day in [
            "2026-02-30",
            "2026-04-31",
            "2026-13-01",
            "1969-12-31",
            "soon",
        ] {
            assert!(bound(no_day, false).is_err(), "{no_day}");
        }
    }

    #[test]
    fn aggregates_tokens_cache_cost_ttft_speeds_and_date_filters() {
        let day1 = parse_time_bound("2026-04-01", Wall::from_millis(0), false)
            .unwrap()
            .unwrap();
        let day2 = parse_time_bound("2026-04-02", Wall::from_millis(0), false)
            .unwrap()
            .unwrap();
        assert_eq!(format_day(day1), "2026-04-01");
        assert_eq!(format_month(day2), "2026-04");

        let mut agg = Aggregator::new(
            StatsFilter {
                since_ms: Some(day1),
                until_ms: parse_time_bound("2026-04-02", Wall::from_millis(0), true).unwrap(),
                group_by: GroupBy::Model,
                range: Some("2026-04-01".into()),
                ..StatsFilter::default()
            },
            billings(ENDPOINT, Billing::Metered),
        );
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
                http_status: 200,
                ms: 3000,
                output_ms: Some(Stretch::at(500).through(2500)),
                answer_ms: Some(Stretch::at(800).through(2500)),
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
                ended_unix_ms: Some(day1.after(1000)),
                ..Attempt::default()
            }),
        ];
        let mut rows = Vec::new();
        read(&mut agg, "s1", &records, &mut rows);

        let report = agg.finish(Wall::from_millis(NOW));
        assert_eq!(rows.len(), 1);
        assert_eq!(report.summary.attempts, 1);
        assert_eq!(report.summary.requests, 1);
        assert_eq!(report.summary.reported, 1);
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
        assert!(page.contains("$0.05"), "{page}");
    }

    #[test]
    fn a_zero_is_a_hole_on_a_metered_provider_and_the_truth_on_a_plan() {
        // The provider accounts for the request with a zero. Under a metered
        // billing that is a hole, and the estimate recorded beside it is the
        // price; under a plan the zero is exact and no dollar is made of it.
        let priced = |billings: Billings| {
            let record = with(
                attempt(Some(usage(1_000, 0, 0, Some(0.0))), NOW),
                |attempt| attempt.cost_usd_estimate = Some(0.003),
            );

            report_with(&[frame("claude-opus"), record], billings).summary
        };

        let metered = priced(billings(ENDPOINT, Billing::Metered));
        assert_eq!(metered.estimated, 1);
        assert_eq!((metered.reported, metered.included), (0, 0));
        assert_eq!(metered.estimated_cost.as_deref(), Some("$0.003"));
        assert_eq!(metered.plan_attempts, 0);

        let planned = priced(billings(ENDPOINT, Billing::Plan));
        assert_eq!(planned.plan_attempts, 1);
        assert_eq!(planned.plan_tokens, 1_010);
        // The class of a plan's price is the exact nothing it charges, and
        // that zero is no dollar: the column says `plan`, and no `$0.00`
        // stands where nothing was billed.
        assert_eq!((planned.reported, planned.included), (0, 1));
        assert_eq!((planned.estimated, planned.unknown), (0, 0));
        assert_eq!(planned.estimated_usd, 0.0);
        assert_eq!((planned.cost, planned.estimated_cost), (None, None));
        // No saving is booked for a plan: neither side of one is a price.
        assert_eq!(planned.cache_saved_usd, 0.0);
    }

    #[test]
    fn a_plan_is_counted_and_never_priced() {
        let record = with(
            attempt(Some(usage(1_000, 0, 0, Some(0.5))), NOW),
            |attempt| {
                attempt.cost_usd_estimate = Some(0.25);
                attempt.cold_usd_estimate = Some(9.0);
            },
        );
        let records = [frame("claude-opus"), record];
        let report = report_with(&records, billings(ENDPOINT, Billing::Plan));
        let page = render_text(&report, 80);

        // The price the provider gave is not shown anywhere, and the row says
        // what the plan used instead.
        assert!(page.contains("plan"), "{page}");
        assert!(!page.contains("$0.50"), "{page}");
        assert!(page.contains("not billed per token"), "{page}");
        assert!(page.contains("1 attempt · 1.0K tokens"), "{page}");
        assert!(!page.contains("saved"), "{page}");
        assert_eq!(cost_cell(&report.summary), "plan");
    }

    #[test]
    fn a_provider_the_file_no_longer_names_is_counted_and_said() {
        // Without a billing an attempt is priced as metered, so its dollars
        // still show; the report says how many were not mapped, since one of
        // them may be a plan's.
        let report = report_with(
            &[
                frame("claude-opus"),
                attempt(Some(usage(1_000, 0, 0, Some(0.5))), NOW),
            ],
            Billings::default(),
        );
        let page = render_text(&report, 80);

        assert_eq!(report.summary.unmapped, 1);
        assert_eq!(report.summary.reported, 1);
        assert!(page.contains("billing"), "{page}");
        assert!(page.contains("no longer names"), "{page}");
    }

    #[test]
    fn the_four_classes_are_the_attempts_they_are_counted_with() {
        let report = report_of(&[
            frame("claude-opus"),
            // The provider priced it.
            attempt(Some(usage(1_000, 0, 0, Some(0.5))), NOW),
            // Nothing spent, nothing charged: exact, and not a hole.
            attempt(
                Some(Usage {
                    completion_tokens: 0,
                    ..usage(0, 0, 0, Some(0.0))
                }),
                NOW,
            ),
            // Nobody priced it and a rate did.
            with(attempt(Some(usage(1_000, 0, 0, None)), NOW), |attempt| {
                attempt.cost_usd_estimate = Some(0.125);
            }),
            // Nobody priced it at all: a connection that never answered.
            attempt(None, NOW),
        ]);
        let s = &report.summary;

        assert_eq!(
            (s.reported, s.included, s.estimated, s.unknown),
            (1, 1, 1, 1)
        );
        assert_eq!(
            s.reported + s.included + s.estimated + s.unknown,
            s.attempts
        );
        assert_eq!(s.cost.as_deref(), Some("$0.50"));
        assert_eq!(s.estimated_cost.as_deref(), Some("$0.13"));

        let page = render_text(&report, 100);
        // The priced responses are summed, and the sum nobody pinned down is counted.
        assert!(page.contains("$0.63"), "{page}");
        assert!(page.contains("1 unknown"), "{page}");
        assert!(!page.contains('≥'), "{page}");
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
        let mut agg = Aggregator::new(StatsFilter::default(), Billings::default());
        let mut rows = Vec::new();
        {
            let mut cursor = agg.session("s1".into());
            let mut emit = |row: &AttemptRow| rows.push(row.clone());
            let attempt =
                serde_json::to_string(&attempt(Some(usage(1_000, 0, 0, Some(0.25))), NOW)).unwrap();

            cursor.line(old, &mut emit);
            cursor.line(&attempt, &mut emit);
        }

        let report = agg.finish(Wall::from_millis(NOW));
        assert_eq!(report.skipped_lines, 0);
        assert_eq!(rows[0].model, "deepseek-v4.1-flash");
        assert_eq!(rows[0].provider, "opencode.ai");
        assert_eq!(rows[0].wire, "chat_completions");
        assert_eq!(report.buckets[0].key, "deepseek-v4.1-flash");
    }

    #[test]
    fn a_line_no_reader_takes_is_counted() {
        let mut agg = Aggregator::new(StatsFilter::default(), Billings::default());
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

        let report = agg.finish(Wall::from_millis(NOW));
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
            r#""content":"out","result":{"status":"exited","exit_code":0}}}"#
        );
        let counts = |purpose: Option<Purpose>| {
            let mut agg = Aggregator::new(
                StatsFilter {
                    purpose,
                    ..StatsFilter::default()
                },
                Billings::default(),
            );
            let mut emit = |_: &AttemptRow| {};
            let mut cursor = agg.session("s1".into());

            cursor.line(tool, &mut emit);
            let attempt =
                serde_json::to_string(&attempt(Some(usage(1_000, 0, 0, Some(0.25))), NOW)).unwrap();

            cursor.line(&attempt, &mut emit);
            drop(cursor);
            let report = agg.finish(Wall::from_millis(NOW));
            let page = render_text(&report, 80);

            (report.summary.tool_calls, page)
        };

        let (all, page) = counts(None);
        assert_eq!(all, 1);
        assert!(page.contains("tools"), "{page}");

        let (reply, page) = counts(Some(Purpose::Reply));
        assert_eq!(reply, 0);
        assert!(!page.contains("tools"), "{page}");
        assert!(!page.contains("purpose"), "{page}");
    }

    #[test]
    fn a_request_is_counted_of_the_attempts_that_answer_it() {
        let retried = |times: u32, ended_ms: u64| {
            with(
                attempt(Some(usage(1_000, 0, 0, Some(0.25))), ended_ms),
                |attempt| {
                    attempt.attempt = times;
                },
            )
        };
        // Three attempts, of which the second retried the first: two requests.
        let report = report_of(&[retried(1, NOW), retried(2, NOW), retried(1, NOW)]);
        let s = &report.summary;

        assert_eq!((s.attempts, s.retried_attempts, s.requests), (3, 1, 2));

        // A filter that admits the retry alone still counts its request: the
        // group began with an attempt the view cannot see.
        let mut agg = Aggregator::new(
            StatsFilter {
                since_ms: Some(Wall::from_millis(NOW - 1)),
                ..StatsFilter::default()
            },
            Billings::default(),
        );
        read(
            &mut agg,
            "s1",
            &[retried(1, NOW - 10), retried(2, NOW)],
            &mut Vec::new(),
        );
        let report = agg.finish(Wall::from_millis(NOW));
        assert_eq!(report.summary.attempts, 1);
        assert_eq!(report.summary.requests, 1);
    }

    #[test]
    fn a_retry_admitted_alone_still_counts_one_request() {
        // Attempt one ended before the window, its retry inside it.
        let first = with(
            attempt(Some(usage(1_000, 0, 0, Some(0.25))), NOW - 10),
            |a| {
                a.attempt = 1;
            },
        );
        let retry = with(
            attempt(Some(usage(1_000, 0, 0, Some(0.25))), NOW - 1),
            |a| {
                a.attempt = 2;
            },
        );
        let mut agg = Aggregator::new(
            StatsFilter {
                since_ms: Some(Wall::from_millis(NOW - 5)),
                ..StatsFilter::default()
            },
            Billings::default(),
        );
        read(&mut agg, "s1", &[first, retry], &mut Vec::new());

        let report = agg.finish(Wall::from_millis(NOW));
        assert_eq!(report.summary.attempts, 1);
        assert_eq!(report.summary.requests, 1);
    }

    #[test]
    fn each_purpose_is_counted_and_cache_writes_split_by_ttl() {
        let summary = with(attempt(Some(usage(1_000, 0, 0, Some(0.25))), NOW), |a| {
            a.purpose = Purpose::Summary;
        });
        let warm = with(attempt(Some(usage(1_000, 0, 0, Some(0.25))), NOW), |a| {
            a.purpose = Purpose::Warm;
        });
        let written = attempt(
            Some(Usage {
                cache_write_1h_tokens: Some(400),
                ..usage(1_000, 0, 500, Some(0.25))
            }),
            NOW,
        );
        let report = report_of(&[
            attempt(Some(usage(1_000, 0, 0, Some(0.25))), NOW),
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
        assert_eq!((s.cache_write_tokens, s.cache_write_1h_tokens), (500, 400));
        assert_eq!(s.cache_write_5m_tokens, 100);

        let page = render_text(&report, 100);
        assert!(page.contains("1h 400"), "{page}");
        assert!(page.contains("5m 100"), "{page}");
        assert!(page.contains("reply 2 · summary 1 · warm 1"), "{page}");
    }

    #[test]
    fn only_a_prefix_that_should_have_been_warm_is_a_miss() {
        // (first prompt, its write, its 1h part, second prompt, its read, its
        // write, gap)
        let cases = [
            // The provider held 40K and read nothing of it back: lost.
            (40_000, 40_000, 40_000, 41_000, 0, 41_000, 60_000, 1),
            // Below the shortest prefix a provider caches at all.
            (1_000, 1_000, 0, 1_200, 0, 1_200, 60_000, 0),
            // Most of the prefix came back from the cache.
            (40_000, 40_000, 0, 41_000, 39_000, 2_000, 60_000, 0),
            // Longer ago than the five minutes this one bought: expired.
            (40_000, 40_000, 0, 41_000, 0, 41_000, 600_000, 0),
            // The same gap, an hour bought instead: still warm, and lost.
            (40_000, 40_000, 40_000, 41_000, 0, 41_000, 600_000, 1),
            // A compaction rewrote the context: the prefix changed by design.
            (40_000, 40_000, 40_000, 10_000, 0, 10_000, 60_000, 0),
            // Most of the prompt was neither read nor written: a partial
            // write of the tail, not the prefix again.
            (40_000, 40_000, 40_000, 41_000, 0, 20_000, 60_000, 0),
        ];

        for (first, write, hour, second, read, wrote, gap, expected) in cases {
            let records = [
                attempt(
                    Some(Usage {
                        cache_write_1h_tokens: (hour > 0).then_some(hour),
                        ..usage(first, 0, write, Some(0.5))
                    }),
                    NOW,
                ),
                attempt(Some(usage(second, read, wrote, Some(0.5))), NOW + gap),
            ];
            // A minute and a half after the last of them, so the age it
            // reports is the one this test made.
            let age = 90_000;
            let report = report_at(
                &records,
                billings(ENDPOINT, Billing::Metered),
                NOW + gap + age,
            );
            let s = &report.summary;
            let case = (first, second, read, wrote, gap);

            assert_eq!(s.cache_misses, expected, "{case:?}");
            assert_eq!(s.recached_tokens, expected * wrote, "{case:?}");
            // No miss has no age: nothing is older than nothing.
            assert_eq!(
                s.last_miss_age_ms,
                (expected > 0).then_some(age),
                "{case:?}"
            );
        }
    }

    #[test]
    fn another_frame_forgets_the_prefix_and_a_shorter_one_replaces_it() {
        let sent = |prompt: u64, ended: u64| {
            attempt(
                Some(Usage {
                    cache_write_tokens: Some(prompt),
                    cache_write_1h_tokens: Some(prompt),
                    ..usage(prompt, 0, prompt, Some(0.5))
                }),
                ended,
            )
        };
        let lost = |records: &[Record]| report_of(records).summary.cache_misses;

        // The same model and provider, moments later: the prefix was warm.
        assert_eq!(lost(&[sent(40_000, NOW), sent(41_000, NOW + 1_000)]), 1);
        // Another model is another cache, whatever the hour.
        assert_eq!(
            lost(&[
                frame("a"),
                sent(40_000, NOW),
                frame("b"),
                sent(41_000, NOW + 1_000)
            ]),
            0
        );
        // Another provider too.
        assert_eq!(
            lost(&[
                frame_at("a", ENDPOINT),
                sent(40_000, NOW),
                frame_at("a", "https://other.example/v1/messages"),
                sent(41_000, NOW + 1_000)
            ]),
            0
        );
        // A rewind or a compaction left a shorter context: it became the
        // prefix, and what follows it is measured against that, not the old
        // one.
        assert_eq!(
            lost(&[
                sent(40_000, NOW),
                sent(10_000, NOW + 1_000),
                sent(11_000, NOW + 2_000)
            ]),
            1
        );
    }

    #[test]
    fn a_miss_is_the_sessions_and_not_the_filters() {
        // The view picks the second attempt alone; the prefix it wrote was the
        // first one's, and the miss is still the session's fact.
        let mut agg = Aggregator::new(
            StatsFilter {
                since_ms: Some(Wall::from_millis(NOW + 1)),
                ..StatsFilter::default()
            },
            Billings::default(),
        );
        read(
            &mut agg,
            "s1",
            &[
                attempt(Some(usage(40_000, 0, 40_000, Some(0.5))), NOW),
                attempt(Some(usage(41_000, 0, 41_000, Some(0.5))), NOW + 60_000),
            ],
            &mut Vec::new(),
        );

        let report = agg.finish(Wall::from_millis(NOW + 60_000));
        assert_eq!(report.summary.attempts, 1);
        assert_eq!(report.summary.cache_misses, 1);
        assert_eq!(report.summary.last_miss_age_ms, Some(0));
    }

    #[test]
    fn money_is_written_as_dollars_writes_it() {
        // Four decimals wrote a fraction of a cent as one, and a four-figure
        // spend with digits it never had. `dollars` writes both.
        let mut agg = Aggregator::new(StatsFilter::default(), Billings::default());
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
        let page = render_text(&agg.finish(Wall::from_millis(NOW)), 200);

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
        let mut agg = Aggregator::new(
            StatsFilter {
                group_by: GroupBy::Model,
                ..StatsFilter::default()
            },
            Billings::default(),
        );

        read(&mut agg, "s1", &records, &mut Vec::new());
        agg.finish(Wall::from_millis(NOW))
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
    fn a_saving_is_booked_in_the_class_of_the_attempt_it_was_made_on() {
        let saved = |price: Option<f64>, estimate: Option<f64>| {
            with(attempt(Some(usage(1_000, 900, 0, price)), NOW), |attempt| {
                attempt.cost_usd_estimate = estimate;
                attempt.cold_usd_estimate = Some(0.50);
            })
        };
        let report = report_of(&[
            frame("claude-opus"),
            // The provider priced this one, so what it saved is against a
            // price the provider gave.
            saved(Some(0.10), None),
            // Nobody priced this one: both sides of its saving are a local
            // rate's, and so is the saving.
            saved(None, Some(0.20)),
            // Nobody priced it and no rate could: it saves nothing, since
            // there is no side of a saving to know.
            with(attempt(Some(usage(1_000, 900, 0, None)), NOW), |attempt| {
                attempt.cold_usd_estimate = Some(0.50);
            }),
        ]);
        let s = &report.summary;

        assert!((s.cache_saved_usd - 0.40).abs() < 1e-9, "{s:?}");
        assert_eq!(s.cache_saved.as_deref(), Some("$0.40"));
        assert!((s.estimated_cache_saved_usd - 0.30).abs() < 1e-9, "{s:?}");
        assert_eq!(s.estimated_cache_saved.as_deref(), Some("$0.30"));

        // The page names the estimate as one and never adds it to the sum.
        let page = render_text(&report, 80);

        assert!(page.contains("$0.70 saved"), "{page}");
        assert!(!page.contains("~"), "{page}");
        assert!(!page.contains("est."), "{page}");
    }

    #[test]
    fn the_key_column_is_cut_where_the_page_has_no_room_for_it() {
        // Narrower than the whole table and its dropped columns: the key
        // column itself is cut with `…` down to what a name still reads as,
        // and no line runs past the page at any width.
        for width in [60, 40, 32, 24] {
            let page = render_text(&wide(), width);

            for line in page.lines() {
                assert!(line.chars().count() <= width, "{width}: {line:?}\n{page}");
            }
        }

        // Room for the long name goes first, and the short one stands whole
        // beside it.
        let page = render_text(&wide(), 60);

        assert!(page.contains("claude-sonnet-4-5-with-…"), "{page}");
        assert!(page.contains("qwen4"), "{page}");

        // Narrower, and the heading is cut as the keys are.
        let page = render_text(&wide(), 40);

        assert!(page.lines().any(|line| line.starts_with("mod…")), "{page}");

        // Narrower than any table can be, and what is left is cut rather than
        // let past the page.
        let page = render_text(&wide(), 24);

        assert!(
            page.lines().all(|line| line.chars().count() <= 24),
            "{page}"
        );
    }

    #[test]
    fn the_title_gives_its_parts_up_in_the_order_it_states() {
        // A window whose spend rests on local rates, so the title carries the
        // note that says so beside the range.
        let mut agg = Aggregator::new(
            StatsFilter {
                range: Some("until 2026-04-01".into()),
                ..StatsFilter::default()
            },
            billings(ENDPOINT, Billing::Metered),
        );
        let estimated = with(
            attempt(Some(usage(1_000, 0, 0, Some(0.0))), NOW),
            |attempt| {
                attempt.cost_usd_estimate = Some(0.003);
            },
        );
        read(
            &mut agg,
            "s1",
            &[frame("claude-opus"), estimated],
            &mut Vec::new(),
        );
        let report = agg.finish(Wall::from_millis(NOW));

        assert_eq!(report.summary.estimated, 1);
        let whole = "usage · until 2026-04-01 · local rates";
        assert_eq!(title(&report, whole.chars().count()), whole);

        // One column short, and the note goes: the range stands whole.
        assert_eq!(
            title(&report, whole.chars().count() - 1),
            "usage · until 2026-04-01"
        );

        // Narrower still, and the range is cut with `…` down to the page.
        let cut = title(&report, 20);
        assert!(cut.starts_with("usage · until 2026"), "{cut:?}");
        for width in [20, 12, 8] {
            let cut = title(&report, width);
            assert!(cut.starts_with("usage"), "{width}: {cut:?}");
            assert!(cut.ends_with('…'), "{width}: {cut:?}");
            assert!(cut.chars().count() <= width, "{width}: {cut:?}");
        }
        // Past every part, the word itself is cut rather than let past.
        assert_eq!(title(&report, 5), "usag…");
        assert_eq!(title(&report, 4), "usa…");
        assert_eq!(title(&report, 1), "…");

        // Nothing on the page is let past it at any width, the title included.
        for width in [whole.chars().count(), 47, 24, 20, 12, 8, 5, 4, 2, 1] {
            let page = render_text(&report, width);
            assert_eq!(page.lines().next(), Some(title(&report, width).as_str()));
            for line in page.lines() {
                assert!(line.chars().count() <= width, "{width}: {line:?}\n{page}");
            }
        }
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
        // A cost of four figures keeps its column.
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
    fn a_summary_row_wraps_under_its_label_and_never_past_the_page() {
        let long = |usage: Usage| {
            with(attempt(Some(usage), NOW), |attempt| {
                attempt.usage.as_mut().unwrap().cache_write_1h_tokens = Some(8_300_000);
            })
        };
        // A session busy enough that its token row cannot fit on one line of a
        // 60 column page.
        let records = [
            frame("claude-opus"),
            long(usage(429_000_000, 1_200_000, 12_500_000, Some(0.25))),
            long(usage(429_000_000, 1_200_000, 12_500_000, Some(0.25))),
        ];
        let page = render_text(&report_of(&records), 60);

        assert!(
            page.lines().all(|line| line.chars().count() <= 60),
            "{page}"
        );
        // A row that did not fit goes on under its own body, not past the
        // page: what follows begins in the hanging column.
        let wrapped = page
            .lines()
            .filter(|line| line.starts_with(&" ".repeat(HANGING)))
            .count();
        assert!(wrapped > 0, "{page}");
        // Every row's label is still its first word.
        for label in ["attempts", "purpose", "tokens", "cost", "cache", "latency"] {
            assert!(
                page.lines()
                    .any(|line| line.trim_start().starts_with(label)),
                "{label} in {page}"
            );
        }
    }

    #[test]
    fn an_empty_report_is_one_line() {
        let mut agg = Aggregator::new(
            StatsFilter {
                purpose: Some(Purpose::Summary),
                ..StatsFilter::default()
            },
            Billings::default(),
        );
        read(
            &mut agg,
            "s1",
            &[attempt(Some(usage(1_000, 0, 0, Some(0.25))), NOW)],
            &mut Vec::new(),
        );

        let report = agg.finish(Wall::from_millis(NOW));
        assert_eq!(report.summary.attempts, 0);
        assert_eq!(report.all_time_attempts, 1);
        assert_eq!(
            render_text(&report, 80),
            "no attempts match (1 in all time)\n"
        );
    }

    #[test]
    fn every_surface_reads_the_scope_the_report_was_asked_for() {
        let mut agg = Aggregator::new(
            StatsFilter {
                range: Some("30d".into()),
                group_by: GroupBy::Provider,
                ..StatsFilter::default()
            },
            Billings::default(),
        );
        read(
            &mut agg,
            "s1",
            &[attempt(Some(usage(1_000, 0, 0, Some(0.25))), NOW)],
            &mut Vec::new(),
        );
        let report = agg.finish(Wall::from_millis(NOW));

        assert_eq!(report.scope(), "30d");
        let page = render_text(&report, 80);
        assert!(page.starts_with("usage · 30d"), "{page}");
        assert!(page.contains("provider"), "{page}");
    }
}
