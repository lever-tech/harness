//! Token counts as providers report them, their totals, and a local cost
//! estimate. Never a bill.
use crate::error::{Error, Result};
use crate::json::Int;
use crate::model::CacheTtl;
use crate::record::{Attempt, Purpose};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Cached input tokens read from the provider cache, when the wire reports
    /// them as a breakdown of `prompt_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    /// Input tokens written to an explicit provider cache, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    /// The part of `cache_write_tokens` kept for an hour, when Claude
    /// reports it: such writes cost more than five-minute ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_tokens: Option<u64>,
    /// Output tokens spent on reasoning, when the wire reports them as a
    /// breakdown of `completion_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    /// Provider-reported cost in USD, when the provider accounts for it
    /// (OpenRouter). Never synthesized from local rates.
    #[serde(default, rename = "cost", skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}
/// The keys of one wire's usage object, by role: the prompt count, the
/// completion count, and the objects that break each one down.
const CHAT_KEYS: [&str; 4] = [
    "prompt_tokens",
    "completion_tokens",
    "prompt_tokens_details",
    "completion_tokens_details",
];
const RESPONSES_KEYS: [&str; 4] = [
    "input_tokens",
    "output_tokens",
    "input_tokens_details",
    "output_tokens_details",
];
impl Usage {
    /// Usage as either wire reports it: chat's `prompt_tokens` or Responses'
    /// `input_tokens`, with cache counts as a breakdown of the prompt. One
    /// object is one wire's shape: a chat count beside a Responses count is
    /// no usage at all. DeepSeek's `prompt_cache_hit_tokens`, and a top-level
    /// `cached_tokens`, are cached input where a details object gives none.
    pub fn parse(usage: &Value) -> Result<Self> {
        let named = |keys: &[&str; 4]| keys.iter().any(|key| usage.get(*key).is_some());
        let (chat, responses) = (named(&CHAT_KEYS), named(&RESPONSES_KEYS));
        if chat && responses {
            return Err(Error::new("InvalidUsage"));
        }
        let [prompt, completion, split, output] = if chat { CHAT_KEYS } else { RESPONSES_KEYS };
        let count = |name: &str| {
            usage
                .get(name)
                .and_then(Value::as_u64)
                .ok_or(Error::new("InvalidUsage"))
        };
        let split = usage.get(split);
        let detail = |name: &str| {
            let details = split?;
            details.get(name).and_then(Value::as_u64)
        };
        let cached = detail("cached_tokens")
            .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
            .or_else(|| usage.get("cached_tokens").and_then(Value::as_u64));
        let prompt = count(prompt)?;
        let mut completion = count(completion)?;
        let mut reasoning = usage
            .get(output)
            .and_then(|details| details.get("reasoning_tokens"))
            .and_then(Value::as_u64);
        // Gemini bills its thinking as output, counted in `total_tokens` but
        // left out of `completion_tokens` — either omitted from the breakdown
        // (direct API) or reported beside `completion_tokens` (gateways).
        if let Some(hidden) = usage
            .get("total_tokens")
            .and_then(Value::as_u64)
            .and_then(|total| total.checked_sub(prompt.checked_add(completion)?))
            .filter(|&hidden| hidden > 0)
        {
            match reasoning {
                None | Some(0) => {
                    completion += hidden;
                    reasoning = Some(hidden);
                }
                Some(reported) if reported == hidden => {
                    completion += hidden;
                }
                Some(_) => {}
            }
        }
        let usage = Self {
            prompt_tokens: prompt,
            completion_tokens: completion,
            cached_tokens: cached,
            cache_write_tokens: detail("cache_write_tokens"),
            cache_write_1h_tokens: None,
            reasoning_tokens: reasoning,
            cost_usd: usage.get("cost").and_then(Value::as_f64),
        };
        Ok(usage.sanitize())
    }
    /// Claude's usage, whose `input_tokens` leaves out the cached part: the
    /// prompt is it plus the reads and writes.
    pub fn from_anthropic(
        input: u64,
        output: u64,
        cache_read: Option<u64>,
        cache_write: Option<u64>,
        cache_write_1h: Option<u64>,
    ) -> Option<Self> {
        let prompt_tokens = input
            .checked_add(cache_read.unwrap_or(0))?
            .checked_add(cache_write.unwrap_or(0))?;
        let usage = Self {
            prompt_tokens,
            completion_tokens: output,
            cached_tokens: cache_read,
            cache_write_tokens: cache_write,
            cache_write_1h_tokens: cache_write_1h,
            reasoning_tokens: None,
            cost_usd: None,
        };
        Some(usage.sanitize())
    }
    /// Gemini Interactions API usage: `total_output_tokens` excludes
    /// `total_thought_tokens`, so `completion_tokens` sums both while
    /// `reasoning_tokens` records the thought share.
    pub fn from_gemini_interactions(usage: &Value) -> Option<Self> {
        let count = |key: &str| usage.get(key).and_then(Value::as_u64);
        let prompt_tokens = count("total_input_tokens")?;
        let output = count("total_output_tokens")?;
        let thought = count("total_thought_tokens");
        let completion_tokens = output.checked_add(thought.unwrap_or(0))?;
        let usage = Self {
            prompt_tokens,
            completion_tokens,
            cached_tokens: count("total_cached_tokens"),
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: thought,
            cost_usd: None,
        };
        Some(usage.sanitize())
    }
    /// This response's cost at local rates, those of its prompt's size. `None`
    /// when a reported cache component has no rate, so a missing price is never
    /// counted as zero. With a `ttl`, the write rate is that TTL's, so writes of
    /// another TTL, or of one not reported, are unknown too.
    pub fn estimate(&self, cost: &Cost, ttl: Option<CacheTtl>) -> Option<f64> {
        let (prompt, write) = (self.prompt_tokens, self.cache_write_tokens.unwrap_or(0));
        let cost = cost.rates(prompt);
        let hour = match ttl {
            Some(CacheTtl::OneHour) => write,
            _ => 0,
        };
        if ttl.is_some() && self.cache_write_1h_tokens.unwrap_or(0) != hour {
            return None;
        }
        let cached = self.cached_tokens.unwrap_or(0).min(prompt);
        let write = write.min(prompt.saturating_sub(cached));
        let uncached = prompt.saturating_sub(cached).saturating_sub(write);
        let mut total = uncached as f64 * cost.input_usd_per_million
            + self.completion_tokens as f64 * cost.output_usd_per_million;
        if cached > 0 {
            total += cached as f64 * cost.cache_read_usd_per_million?;
        }
        if write > 0 {
            total += write as f64 * cost.cache_write_usd_per_million?;
        }
        Some(total / 1_000_000.0)
    }
    /// What the prompt alone costs with none of it cached, at local rates:
    /// about the price of the next request once the provider's cache has
    /// let go of this one. `written` is how long the provider is asked to
    /// keep a prompt, where it charges for keeping one (Claude): the whole
    /// prompt is then a write.
    pub fn cold(&self, cost: &Cost, written: Option<CacheTtl>) -> Option<f64> {
        let prompt = self.prompt_tokens;
        let hour = written.map(|ttl| match ttl {
            CacheTtl::OneHour => prompt,
            CacheTtl::FiveMinutes => 0,
        });

        let cold = Self {
            prompt_tokens: prompt,
            completion_tokens: 0,
            cached_tokens: None,
            cache_write_tokens: written.map(|_| prompt),
            cache_write_1h_tokens: hour,
            reasoning_tokens: None,
            cost_usd: None,
        };

        cold.estimate(cost, written)
    }
    /// A nonsensical reported cost is discarded, not propagated or guessed.
    /// Cache counts that exceed the prompt total are dropped as inconsistent,
    /// and so is a reasoning count that exceeds the output.
    pub(crate) fn sanitize(mut self) -> Self {
        let output = self.completion_tokens;
        self.reasoning_tokens = self.reasoning_tokens.filter(|&n| n <= output);
        let sane = |cost: &f64| cost.is_finite() && (0.0..=1_000_000.0).contains(cost);
        self.cost_usd = self.cost_usd.filter(sane);
        let (read, write) = (self.cached_tokens, self.cache_write_tokens);
        if read
            .unwrap_or(0)
            .checked_add(write.unwrap_or(0))
            .is_none_or(|cached| cached > self.prompt_tokens)
        {
            self.cached_tokens = None;
            self.cache_write_tokens = None;
        }
        let write = self.cache_write_tokens;
        self.cache_write_1h_tokens =
            (self.cache_write_1h_tokens).filter(|&n| write.is_some_and(|w| n <= w));
        self
    }
    /// The same reply accounted twice. A provider may repeat the accounting
    /// exactly, fill in a breakdown the first frame left out (OpenCode Go
    /// reports the cache counts only on the trailing frame), or send a running
    /// total that grows as the reply streams (Gemini repeats its usage on every
    /// chunk with more completion tokens). A repeat keeps the later count, and
    /// a count may only grow: one that shrinks is a fault.
    pub fn refine(self, other: Self) -> Option<Self> {
        let grow = |first: u64, second: u64| (second >= first).then_some(second);
        let count = |first: Option<u64>, second: Option<u64>| match (first, second) {
            (Some(first), Some(second)) => grow(first, second).map(Some),
            (first, second) => Some(second.or(first)),
        };
        let cost = match (self.cost_usd, other.cost_usd) {
            (Some(first), Some(second)) => (second >= first).then_some(Some(second))?,
            (first, second) => second.or(first),
        };
        Some(
            Self {
                prompt_tokens: grow(self.prompt_tokens, other.prompt_tokens)?,
                completion_tokens: grow(self.completion_tokens, other.completion_tokens)?,
                cached_tokens: count(self.cached_tokens, other.cached_tokens)?,
                cache_write_tokens: count(self.cache_write_tokens, other.cache_write_tokens)?,
                cache_write_1h_tokens: count(
                    self.cache_write_1h_tokens,
                    other.cache_write_1h_tokens,
                )?,
                reasoning_tokens: count(self.reasoning_tokens, other.reasoning_tokens)?,
                cost_usd: cost,
            }
            .sanitize(),
        )
    }
}
/// How a provider bills a request: by the token, or not at all. A plan counts
/// what a request used and charges nothing for it, so a provider that says
/// `cost: 0` on every success is saying so.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Billing {
    /// Charged by the token: a price is a real one, and a zero against real
    /// tokens is a hole in the provider's accounting.
    #[default]
    Metered,
    /// Not billed per token: no dollars anywhere, and a reported zero is the
    /// truth about the request rather than a hole.
    Plan,
}

/// What class a response's price falls in. Every response is exactly one of
/// these, so the four counts add up to the responses counted beside them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Price {
    /// The provider priced it, above zero.
    Reported,
    /// The provider charged nothing for it: an exact zero, never a bound.
    Included,
    /// Nobody priced it and local rates did.
    Estimated,
    /// Nobody priced it and no rate could: the spend is unknown.
    Unknown,
}

impl Price {
    /// Whether the price is exact: a provider's own figure, zero or not.
    pub fn exact(self) -> bool {
        matches!(self, Self::Reported | Self::Included)
    }
}

/// How a configuration says each provider and model bills, keyed by what a
/// session log keeps of them: the endpoint a frame names, and the model id it
/// names there. A model is keyed by both, since one id may be served by two
/// providers that bill differently, and its own record wins over its
/// provider's, as it does in the file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Billings {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    endpoints: BTreeMap<String, Billing>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    models: BTreeMap<String, BTreeMap<String, Billing>>,
}

impl Billings {
    pub fn endpoint(&mut self, endpoint: &str, billing: Billing) {
        self.endpoints.insert(endpoint.to_owned(), billing);
    }

    /// What the model `id` of `endpoint` says of itself: the same id may be
    /// served by another provider that bills differently.
    pub fn model(&mut self, endpoint: &str, id: &str, billing: Billing) {
        self.models
            .entry(endpoint.to_owned())
            .or_default()
            .insert(id.to_owned(), billing);
    }

    /// How the provider of a frame bills: by the model it names at that
    /// endpoint, else by the endpoint, else nothing at all. Nothing is what a
    /// provider renamed or dropped after the fact leaves.
    pub fn of(&self, endpoint: &str, model: &str) -> Option<Billing> {
        self.models
            .get(endpoint)
            .and_then(|models| models.get(model))
            .or_else(|| self.endpoints.get(endpoint))
            .copied()
    }
}

/// What one response cost, and which class that is. The provider's own price
/// wins; a zero it reported is exact where its billing says so (a plan, or a
/// request that spent nothing) and a hole otherwise, where the estimate
/// recorded with the response stands in. Never a bill.
pub fn price(usage: Option<Usage>, estimate: Option<f64>, billing: Billing) -> (Price, f64) {
    let sane = |cost: &f64| cost.is_finite() && (0.0..=1_000_000.0).contains(cost);
    let estimate = estimate.filter(sane);
    let Some(usage) = usage.map(Usage::sanitize) else {
        return match estimate {
            Some(cost) => (Price::Estimated, cost),
            None => (Price::Unknown, 0.0),
        };
    };
    let spent = usage.prompt_tokens != 0 || usage.completion_tokens != 0;
    let estimated = || match estimate {
        Some(cost) => (Price::Estimated, cost),
        None => (Price::Unknown, 0.0),
    };

    match usage.cost_usd.filter(sane) {
        Some(cost) if cost != 0.0 => (Price::Reported, cost),
        Some(_) if billing == Billing::Plan || !spent => (Price::Included, 0.0),
        _ => estimated(),
    }
}

/// The shortest span a measured rate may cover. A shorter one is a burst: the
/// stream arrived at once, so its timing says nothing about the model.
const MEASURED_MIN_MS: u64 = 1000;

/// Tokens over the milliseconds they took: timed by the server, or
/// `measured` from the stream by the harness.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rate {
    pub tokens: u64,
    pub ms: u64,
    pub measured: bool,
}
impl Rate {
    /// A rate measured over a span of streaming. Under a second the span is a
    /// burst, not a measurement: it times buffering, not the model, so there
    /// is no rate. No countable token is no interval to time either.
    pub(crate) fn measured(tokens: u64, ms: u64) -> Option<Self> {
        (tokens > 0 && ms >= MEASURED_MIN_MS).then_some(Self {
            tokens,
            ms,
            measured: true,
        })
    }
    pub(crate) fn add(&mut self, other: Rate) {
        self.tokens = self.tokens.saturating_add(other.tokens);
        self.ms = self.ms.saturating_add(other.ms);
        self.measured |= other.measured;
    }
}
/// How fast one response went: encode reads the prompt, decode writes the
/// reply.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Speed {
    pub encode: Option<Rate>,
    pub decode: Option<Rate>,
}
impl Speed {
    /// llama.cpp's `timings`. Its prompt count leaves out tokens reused from
    /// its cache. Malformed timings are ignored, as they only inform.
    pub fn timings(timings: &Value) -> Self {
        let rate = |tokens, ms| {
            let tokens = timings.get(tokens)?.as_u64()?;
            let ms = timings.get(ms)?.as_f64().filter(|ms| *ms >= 0.0)?;
            Some(Rate {
                tokens,
                ms: ms.round() as u64,
                measured: false,
            })
        };
        Self {
            encode: rate("prompt_n", "prompt_ms"),
            decode: rate("predicted_n", "predicted_ms"),
        }
    }
}
/// Recorded token totals, not a bill. A missing usage record makes cost unknown.
/// A status carries it whole, so a bounded replay restores all accounting.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct UsageTotal {
    pub prompt: u64,
    pub completion: u64,
    /// Recorded cached-input reads; totals only, never per-response.
    pub cached: u64,
    /// Recorded explicit cache writes; totals only.
    pub cache_write: u64,
    /// The part of them reported as kept for an hour.
    pub cache_write_1h: u64,
    /// Recorded reasoning output; totals only.
    pub reasoning: u64,
    pub last: Option<Usage>,
    /// Every exchange so far reported usage the total could count, and the
    /// sums did not overflow. A failure makes it false unless it is a cancel
    /// that reported its usage.
    pub complete: bool,
    /// How the provider bills what this total counts: a plan has no dollars
    /// at all, and a zero it reports is exact rather than a hole.
    #[serde(default)]
    pub billing: Billing,
    /// Sum of the prices the provider gave, its exact zeroes included.
    pub cost_usd: f64,
    /// Sum of the local estimates that stood in where nobody gave a price.
    pub estimated_usd: f64,
    /// How many responses fell in each class: `reported` and `included` are
    /// exact, `estimated` is a local rate's, `unknown` is nobody's. A failed
    /// exchange that may have metered less than it spent is counted unknown
    /// too: what it cost is not pinned down either.
    pub reported: u64,
    pub included: u64,
    pub estimated: u64,
    pub unknown: u64,
    /// Metered prompt plus completion tokens whose response had no price.
    #[serde(default, skip_serializing_if = "zero_tokens")]
    pub unpriced_tokens: u64,
    /// Some spending was not metered, including a failed exchange's unknown suffix.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unmetered: bool,
    /// Summed rates of the responses that reported or measured one.
    pub encode: Rate,
    pub decode: Rate,
}
fn zero_tokens(tokens: &u64) -> bool {
    *tokens == 0
}
impl Default for UsageTotal {
    fn default() -> Self {
        Self {
            prompt: 0,
            completion: 0,
            cached: 0,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning: 0,
            last: None,
            complete: true,
            billing: Billing::default(),
            cost_usd: 0.0,
            estimated_usd: 0.0,
            reported: 0,
            included: 0,
            estimated: 0,
            unknown: 0,
            unpriced_tokens: 0,
            unmetered: false,
            encode: Rate::default(),
            decode: Rate::default(),
        }
    }
}
impl UsageTotal {
    /// Counts what `attempt` adds: the tokens and speed of a reply, or of one
    /// that failed after its usage arrived; or, for one that failed after
    /// output began without it, tokens spent but never counted.
    pub fn count(&mut self, attempt: &Attempt) {
        let last = self.last;
        let cancelled = attempt.error.as_deref() == Some(Error::CANCELLED);

        // A cancel that carries usage reports what it spent; one without usage
        // is unknown, and a broken or refused response may have metered only
        // part of its output. Neither is pinned down: it may have metered
        // less than it used, so its spend is unknown like a price nobody gave.
        if attempt.error.is_some() && !(cancelled && attempt.usage.is_some()) {
            self.complete = false;
            self.unmetered = true;
            self.unknown += 1;
        }

        if attempt.error.is_none() || attempt.usage.is_some() {
            self.add(attempt.usage, attempt.cost_usd_estimate);
            self.timed(attempt.speed());
        } else if attempt.output_ms.is_some() {
            self.add(None, None);
        }

        // A summary is counted, and is not the last usage a reply reported.
        if attempt.purpose == Purpose::Summary {
            self.last = last;
        }
    }

    /// Adds one response's usage, and the cost estimated for it when it was
    /// recorded, in the class `price` reads under the billing in force.
    /// Recorded usage gets the same checks as usage fresh from the wire.
    fn add(&mut self, usage: Option<Usage>, estimate: Option<f64>) {
        let usage = usage.map(Usage::sanitize);
        self.last = usage;
        let (class, cost) = price(usage, estimate, self.billing);

        match class {
            Price::Reported => {
                self.cost_usd += cost;
                self.reported += 1;
            }
            Price::Included => {
                self.cost_usd += cost;
                self.included += 1;
            }
            Price::Estimated => {
                self.estimated_usd += cost;
                self.estimated += 1;
            }
            Price::Unknown => {
                self.unknown += 1;

                let tokens = usage.map_or(0, |usage| {
                    usage.prompt_tokens.saturating_add(usage.completion_tokens)
                });
                self.unpriced_tokens = self.unpriced_tokens.saturating_add(tokens);
            }
        }

        let Some(usage) = usage else {
            self.complete = false;
            self.unmetered = true;
            return;
        };
        match (
            self.prompt.checked_add(usage.prompt_tokens),
            self.completion.checked_add(usage.completion_tokens),
            self.cached.checked_add(usage.cached_tokens.unwrap_or(0)),
            self.cache_write
                .checked_add(usage.cache_write_tokens.unwrap_or(0)),
            self.cache_write_1h
                .checked_add(usage.cache_write_1h_tokens.unwrap_or(0)),
            self.reasoning
                .checked_add(usage.reasoning_tokens.unwrap_or(0)),
        ) {
            (
                Some(prompt),
                Some(completion),
                Some(cached),
                Some(cache_write),
                Some(cache_write_1h),
                Some(reasoning),
            ) => {
                self.prompt = prompt;
                self.completion = completion;
                self.cached = cached;
                self.cache_write = cache_write;
                self.cache_write_1h = cache_write_1h;
                self.reasoning = reasoning;
            }
            _ => self.complete = false,
        }
    }
    fn timed(&mut self, speed: Speed) {
        self.encode.add(speed.encode.unwrap_or_default());
        self.decode.add(speed.decode.unwrap_or_default());
    }
    /// The money so far: every priced response summed, and how much spending
    /// nobody pinned down. Nothing on a plan, which is not billed per token,
    /// and nothing before a response has a price.
    pub fn money(&self) -> Option<String> {
        if self.billing == Billing::Plan {
            return None;
        }
        let exact = self.reported + self.included;

        money_parts(
            self.cost_usd,
            self.estimated_usd,
            exact,
            self.estimated,
            self.unknown,
        )
    }
    /// The money so far as one figure: what a status bar says.
    pub fn money_short(&self) -> Option<String> {
        if self.billing == Billing::Plan {
            return None;
        }

        money_short(
            self.cost_usd,
            self.estimated_usd,
            self.reported + self.included,
            self.estimated,
            self.unknown,
        )
    }
    /// The exact spend as a bare number, for a template that formats one: a
    /// plan has none at all, and neither has a session nothing priced.
    pub fn cost_number(&self) -> Option<f64> {
        match self.billing {
            Billing::Plan => None,
            Billing::Metered => (self.reported + self.included > 0).then_some(self.cost_usd),
        }
    }
}
/// A spend in parts: every priced response summed, and how much spending
/// nobody pinned down. Nothing when there is no dollar and no unknown in it
/// at all.
pub fn money_parts(
    cost_usd: f64,
    estimated_usd: f64,
    exact: u64,
    estimated: u64,
    unknown: u64,
) -> Option<String> {
    let mut parts = Vec::new();

    if exact + estimated > 0 {
        let total = match exact > 0 {
            true => cost_usd,
            false => 0.0,
        } + match estimated > 0 {
            true => estimated_usd,
            false => 0.0,
        };
        parts.push(dollars(total));
    }
    if unknown > 0 {
        parts.push(format!("{unknown} unknown"));
    }
    match parts.is_empty() {
        true => None,
        false => Some(parts.join(" · ")),
    }
}

/// A spend as one figure. Nothing when nothing had a price.
pub fn money_short(
    cost_usd: f64,
    estimated_usd: f64,
    exact: u64,
    estimated: u64,
    _unknown: u64,
) -> Option<String> {
    if exact + estimated == 0 {
        return None;
    }
    let total = match exact > 0 {
        true => cost_usd,
        false => 0.0,
    } + match estimated > 0 {
        true => estimated_usd,
        false => 0.0,
    };

    Some(dollars(total))
}

/// Dollars, in cents from half of one (`$0.12`, `$3.40`, `$0.01`), and below
/// that down to the first digit that is not zero (`$0.002`, `$0.0004`). Every
/// amount rounds up, never down, so a positive spend never reads as less
/// than it was, nor as `$0.00`.
pub fn dollars(cost: f64) -> String {
    if !cost.is_finite() || cost <= 0.0 {
        return "$0.00".into();
    }
    // Two decimals show a cent from half of one; below that they show
    // nothing, and the count goes on to the first digit that is not zero.
    let decimals = match cost >= 0.005 {
        true => 2,
        false => (-cost.log10().floor() as i32).clamp(2, 12) as u32,
    };
    let factor = 10u128.pow(decimals);
    let scaled = cost * factor as f64;
    let mut units = scaled.round() as u128;
    // The nearest unit is not enough when it rounds down: the price is the
    // one above. The comparison keeps a hair of slack for what the binary
    // fraction cannot hold, so a tenth stays a tenth.
    if (units as f64) / (factor as f64) < cost * (1.0 - 1e-12) {
        units += 1;
    }
    let (whole, fraction) = (units / factor, units % factor);
    let mut text = format!("{whole}.{fraction:0width$}", width = decimals as usize);
    if decimals > 2 {
        while text.ends_with('0') {
            text.pop();
        }
    }
    format!("${text}")
}

/// Local per-million-token USD rates for one profile, used only for a TUI
/// estimate when the provider does not report cost. Never a bill.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Cost {
    pub input_usd_per_million: f64,
    pub output_usd_per_million: f64,
    #[serde(default)]
    pub cache_read_usd_per_million: Option<f64>,
    #[serde(default)]
    pub cache_write_usd_per_million: Option<f64>,
    #[serde(default)]
    pub above: Option<Above>,
}
/// The rates of a request whose prompt has more than `tokens` tokens: they
/// price the whole request, and none is taken from the base rates.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Above {
    pub tokens: Int<1, 1_000_000_000>,
    pub input_usd_per_million: f64,
    pub output_usd_per_million: f64,
    #[serde(default)]
    pub cache_read_usd_per_million: Option<f64>,
    #[serde(default)]
    pub cache_write_usd_per_million: Option<f64>,
}
impl Cost {
    pub(crate) fn rates(&self, prompt_tokens: u64) -> Self {
        match self.above {
            Some(above) if prompt_tokens > u64::from(above.tokens.get()) => Self {
                input_usd_per_million: above.input_usd_per_million,
                output_usd_per_million: above.output_usd_per_million,
                cache_read_usd_per_million: above.cache_read_usd_per_million,
                cache_write_usd_per_million: above.cache_write_usd_per_million,
                above: None,
            },
            _ => Self {
                above: None,
                ..*self
            },
        }
    }
    pub fn valid(&self) -> bool {
        let valid = |rate: f64| rate.is_finite() && (0.0..=MAX_RATE).contains(&rate);
        let rates = [
            Some(self.input_usd_per_million),
            Some(self.output_usd_per_million),
            self.cache_read_usd_per_million,
            self.cache_write_usd_per_million,
        ];
        // The largest prompt is priced at `above`'s rates.
        let above = self.above.is_none_or(|_| self.rates(u64::MAX).valid());
        rates.into_iter().flatten().all(valid) && above
    }
}
const MAX_RATE: f64 = 1_000_000.0;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    fn log<T: serde::de::DeserializeOwned>(value: Value) -> T {
        serde_json::from_value(value).unwrap()
    }
    /// The total of responses with usage `prompt`/`completion`/`cost` and an estimate.
    fn total(responses: &[(Option<Value>, Option<f64>)]) -> UsageTotal {
        let mut total = UsageTotal::default();
        for (usage, estimate) in responses {
            total.add(usage.clone().map(log), *estimate);
        }
        total
    }
    fn priced(cost: Option<f64>) -> Option<Value> {
        Some(json!({"prompt_tokens":10,"completion_tokens":1,"cost":cost}))
    }
    #[test]
    fn costs_are_rounded_up_from_half_a_cent_and_below() {
        let costs = [
            (0.0, "$0.00"),
            (0.0000123, "$0.00002"),
            (0.0004, "$0.0004"),
            (0.000999, "$0.001"),
            (0.0024, "$0.003"),
            (0.005, "$0.01"),
            (0.005832, "$0.01"),
            (0.009994, "$0.01"),
            (0.1234, "$0.13"),
            (0.1, "$0.10"),
            (1.001, "$1.01"),
            (12.346, "$12.35"),
        ];
        for (cost, text) in costs {
            assert_eq!(dollars(cost), text, "{cost}");
        }
    }

    #[test]
    fn cache_tokens_are_sanitized_and_priced_when_rates_exist() {
        let mut cost: Cost = log(
            json!({"input_usd_per_million":1.0,"output_usd_per_million":2.0,
            "cache_read_usd_per_million":0.1,"cache_write_usd_per_million":1.25}),
        );
        let usage = |prompt, completion, cached, write| -> Usage {
            log(
                json!({"prompt_tokens":prompt,"completion_tokens":completion,
                "cached_tokens":cached,"cache_write_tokens":write}),
            )
        };
        let reply = usage(1000, 100, 400, 200);
        // 400 uncached * 1 + 400 read * 0.1 + 200 write * 1.25 + 100 out * 2.
        let expected = (400.0 + 40.0 + 250.0 + 200.0) / 1_000_000.0;
        assert_eq!(reply.estimate(&cost, None), Some(expected));
        // A reported component without a rate makes the estimate unavailable.
        cost.cache_read_usd_per_million = None;
        assert_eq!(reply.estimate(&cost, None), None);
        // Counts that cannot be a breakdown of the prompt are dropped.
        for (cached, write) in [(11, 1), (6, 6)] {
            let bad = usage(10, 1, cached, write).sanitize();
            assert_eq!((bad.cached_tokens, bad.cache_write_tokens), (None, None));
        }
    }

    #[test]
    fn overflowing_cache_breakdowns_are_dropped_without_losing_counts_or_price() {
        for (read, write, valid) in [
            (u64::MAX, 1, false),
            (1, u64::MAX, false),
            (u64::MAX, 0, true),
            (u64::MAX - 1, 1, true),
        ] {
            let canonical = json!({"prompt_tokens":u64::MAX,"completion_tokens":0,"cost":0.25,
                "cached_tokens":read,"cache_write_tokens":write,"cache_write_1h_tokens":write});
            let sanitized = log::<Usage>(canonical.clone()).sanitize();
            let parsed = Usage::parse(&json!({
                "prompt_tokens": u64::MAX, "completion_tokens": 0, "cost": 0.25,
                "prompt_tokens_details": {"cached_tokens": read, "cache_write_tokens": write}
            }))
            .unwrap();
            for checked in [sanitized, parsed] {
                assert_eq!(checked.prompt_tokens, u64::MAX);
                assert_eq!(checked.completion_tokens, 0);
                assert_eq!(checked.cached_tokens, valid.then_some(read));
                assert_eq!(checked.cache_write_tokens, valid.then_some(write));
                assert_eq!(checked.cost_usd, Some(0.25));
            }
            assert_eq!(sanitized.cache_write_1h_tokens, valid.then_some(write));
            let total = total(&[(Some(canonical), None)]);
            assert_eq!(total.prompt, u64::MAX);
            assert!(total.complete);
            assert_eq!(total.cached, if valid { read } else { 0 });
            assert_eq!(total.cache_write, if valid { write } else { 0 });
            assert_eq!(total.money().as_deref(), Some("$0.25"));
        }
    }

    #[test]
    fn a_prompt_past_the_tier_prices_the_whole_request_at_its_rates() {
        let tiered = |tokens: u64| {
            json!({"input_usd_per_million":1.0,"output_usd_per_million":5.0,
            "cache_read_usd_per_million":0.1,"cache_write_usd_per_million":2.0,
            "above":{"tokens":tokens,"input_usd_per_million":5.0,"output_usd_per_million":25.0,
                "cache_read_usd_per_million":0.5}})
        };
        for (tokens, valid) in [
            (0, false),
            (1, true),
            (1_000_000_000, true),
            (1_000_000_001, false),
        ] {
            let read = serde_json::from_value::<Cost>(tiered(tokens));
            assert_eq!(
                read.is_ok_and(|cost| cost.valid()),
                valid,
                "threshold {tokens}"
            );
        }
        let mut cost: Cost = log(tiered(100));
        let usage = |prompt, cached: Option<u64>, write: Option<u64>| -> Usage {
            log(json!({"prompt_tokens":prompt,"completion_tokens":10,
                "cached_tokens":cached,"cache_write_tokens":write}))
        };
        // Below and at the threshold, the base rates; past it, `above`'s.
        let base = |prompt: u64| Some((prompt as f64 + 50.0) / 1_000_000.0);
        assert_eq!(usage(99, None, None).estimate(&cost, None), base(99));
        assert_eq!(usage(100, None, None).estimate(&cost, None), base(100));
        // 61 uncached * 5 + 40 read * 0.5 + 10 out * 25: cache reads count
        // toward the prompt's size.
        let past = (305.0 + 20.0 + 250.0) / 1_000_000.0;
        assert_eq!(usage(101, Some(40), None).estimate(&cost, None), Some(past));
        // `above` has no write rate, and none comes from the base.
        let written = usage(100, None, Some(1)).estimate(&cost, None);
        assert_eq!(written, Some(151.0 / 1_000_000.0));
        assert_eq!(usage(101, None, Some(1)).estimate(&cost, None), None);
        // `above` has no read rate either, and none comes from the base.
        cost.above.as_mut().unwrap().cache_read_usd_per_million = None;
        assert_eq!(usage(101, Some(40), None).estimate(&cost, None), None);
    }

    #[test]
    fn reasoning_tokens_sum_over_a_turn() {
        let usage = |reasoning: Option<u64>| {
            let usage =
                json!({"prompt_tokens":10,"completion_tokens":100,"reasoning_tokens":reasoning});
            (Some(usage), None)
        };
        let total = total(&[usage(Some(60)), usage(None), usage(Some(20))]);
        assert_eq!(total.reasoning, 80);
    }

    #[test]
    fn rates_come_from_llama_cpp_timings_and_sum_over_a_turn() {
        let timings = json!({
            "cache_n": 900, "prompt_n": 120, "prompt_ms": 150.4,
            "predicted_n": 45, "predicted_ms": 1000.0, "predicted_per_second": 45.0
        });
        let rate = |tokens, ms, measured| Rate {
            tokens,
            ms,
            measured,
        };
        let speed = Speed::timings(&timings);
        assert_eq!(speed.encode, Some(rate(120, 150, false)));
        assert_eq!(speed.decode, Some(rate(45, 1000, false)));
        let negative = Speed::timings(&json!({"prompt_n": -1}));
        assert_eq!(negative, Speed::default());

        let mut total = UsageTotal::default();
        total.timed(speed);
        let decode = Rate::measured(15, 1000);
        total.timed(Speed {
            encode: None,
            decode,
        });
        assert_eq!(total.decode, rate(60, 2000, true));
        let measured = total.decode.measured;
        assert!(measured, "a measured part makes the sum measured");
        assert_eq!(Rate::measured(30, 600), None, "a burst is no rate");
        assert_eq!(Rate::measured(0, 5000), None, "nothing to time");
        assert_eq!(Rate::measured(30, 1000), Some(rate(30, 1000, true)));
    }

    #[test]
    fn reasoning_is_a_breakdown_of_the_output() {
        let chat = json!({"prompt_tokens": 5, "completion_tokens": 9,
            "completion_tokens_details": {"reasoning_tokens": 7}});
        assert_eq!(Usage::parse(&chat).unwrap().reasoning_tokens, Some(7));
        let responses = json!({"input_tokens": 5, "output_tokens": 9,
            "output_tokens_details": {"reasoning_tokens": 10}});
        assert_eq!(Usage::parse(&responses).unwrap().reasoning_tokens, None);
    }

    #[test]
    fn deepseek_and_top_level_cache_counts_are_cached_input() {
        // DeepSeek reports its cache hit beside the prompt, not inside a
        // details object.
        let deepseek = json!({"prompt_tokens": 100, "completion_tokens": 5,
            "prompt_cache_hit_tokens": 60, "prompt_cache_miss_tokens": 40});
        let usage = Usage::parse(&deepseek).unwrap();
        assert_eq!((usage.prompt_tokens, usage.cached_tokens), (100, Some(60)));

        // A top-level `cached_tokens` counts where no details object gives
        // one, and the details object wins where it does.
        let top = json!({"prompt_tokens": 100, "completion_tokens": 5, "cached_tokens": 25});
        assert_eq!(Usage::parse(&top).unwrap().cached_tokens, Some(25));
        let both = json!({"prompt_tokens": 100, "completion_tokens": 5, "cached_tokens": 25,
            "prompt_tokens_details": {"cached_tokens": 40}});
        assert_eq!(Usage::parse(&both).unwrap().cached_tokens, Some(40));

        // Responses' shape reads its own details object, and the top-level
        // count as well.
        let details = json!({"input_tokens": 100, "output_tokens": 5,
            "input_tokens_details": {"cached_tokens": 70}});
        assert_eq!(Usage::parse(&details).unwrap().cached_tokens, Some(70));
        let top = json!({"input_tokens": 100, "output_tokens": 5, "cached_tokens": 20});
        assert_eq!(Usage::parse(&top).unwrap().cached_tokens, Some(20));
    }

    #[test]
    fn an_usage_object_is_one_wires_shape() {
        // A chat count beside a Responses count is no accounting at all.
        for mixed in [
            json!({"prompt_tokens": 10, "output_tokens": 2}),
            json!({"input_tokens": 10, "completion_tokens": 2}),
            json!({"input_tokens": 10, "output_tokens": 2,
                "prompt_tokens_details": {"cached_tokens": 4}}),
        ] {
            let refused = Usage::parse(&mixed).unwrap_err();
            assert_eq!(refused.name(), "InvalidUsage", "{mixed}");
        }
        // A chat-shaped object is missing its completion count, and a shape
        // with neither key is missing both.
        for incomplete in [
            json!({"prompt_tokens": 10, "prompt_tokens_details": {"cached_tokens": 4}}),
            json!({"cost": 0.5}),
        ] {
            let refused = Usage::parse(&incomplete).unwrap_err();
            assert_eq!(refused.name(), "InvalidUsage", "{incomplete}");
        }
    }

    #[test]
    fn thinking_shown_only_in_the_total_is_output() {
        // Direct Gemini: 1,245 thinking tokens appear in `total_tokens` alone.
        let gemini = json!({"prompt_tokens": 59, "completion_tokens": 3, "total_tokens": 1307});
        let parsed = Usage::parse(&gemini).unwrap();
        assert_eq!(
            (parsed.completion_tokens, parsed.reasoning_tokens),
            (1248, Some(1245))
        );

        // A zero stub in `reasoning_tokens` is treated the same as omitted.
        let zero = json!({"prompt_tokens": 59, "completion_tokens": 3, "total_tokens": 1307,
            "completion_tokens_details": {"reasoning_tokens": 0}});
        let parsed = Usage::parse(&zero).unwrap();
        assert_eq!(
            (parsed.completion_tokens, parsed.reasoning_tokens),
            (1248, Some(1245))
        );

        // Gateways reporting `reasoning_tokens` beside `completion_tokens`
        // (`total_tokens == prompt + completion + reasoning`) are not
        // double-counted, whether reasoning exceeds visible output or not.
        for (completion, reasoning, total, expected) in [(3, 1245, 1307, 1248), (10, 5, 74, 15)] {
            let beside = json!({"prompt_tokens": 59, "completion_tokens": completion,
                "total_tokens": total, "completion_tokens_details": {"reasoning_tokens": reasoning}});
            let parsed = Usage::parse(&beside).unwrap();
            assert_eq!(
                (parsed.completion_tokens, parsed.reasoning_tokens),
                (expected, Some(reasoning))
            );
        }

        // A total that the counts already add up to changes nothing.
        let plain = json!({"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15});
        let parsed = Usage::parse(&plain).unwrap();
        assert_eq!(
            (parsed.completion_tokens, parsed.reasoning_tokens),
            (5, None)
        );

        // An inconsistent total does not fabricate extra reasoning on top of
        // a reported `reasoning_tokens` breakdown.
        let mismatch = json!({"prompt_tokens": 5, "completion_tokens": 9, "total_tokens": 20,
            "completion_tokens_details": {"reasoning_tokens": 7}});
        let parsed = Usage::parse(&mismatch).unwrap();
        assert_eq!(
            (parsed.completion_tokens, parsed.reasoning_tokens),
            (9, Some(7))
        );

        // Overflowing `prompt + completion` never panics or invents reasoning.
        let huge =
            json!({"prompt_tokens": u64::MAX, "completion_tokens": 1, "total_tokens": u64::MAX});
        let parsed = Usage::parse(&huge).unwrap();
        assert_eq!(
            (parsed.completion_tokens, parsed.reasoning_tokens),
            (1, None)
        );
    }

    #[test]
    fn refine_rejects_nan_costs_and_sanitizes_merged_breakdowns() {
        let base = Usage::parse(&json!({"prompt_tokens": 100, "completion_tokens": 10,
            "prompt_tokens_details": {"cached_tokens": 80}, "cost": 0.1}))
        .unwrap();
        let next = Usage::parse(&json!({"prompt_tokens": 100, "completion_tokens": 20,
            "prompt_tokens_details": {"cache_write_tokens": 50}, "cost": 0.2}))
        .unwrap();
        // Together, 80 + 50 exceeds the 100-token prompt and is dropped.
        let merged = base.refine(next).unwrap();
        assert_eq!(
            (
                merged.completion_tokens,
                merged.cached_tokens,
                merged.cache_write_tokens
            ),
            (20, None, None)
        );
        assert_eq!(merged.cost_usd, Some(0.2));

        let nan = Usage {
            cost_usd: Some(f64::NAN),
            ..base
        };
        assert_eq!(base.refine(nan), None);
    }

    #[test]
    fn claude_usage_adds_the_cache_to_the_prompt_and_prices_its_ttl() {
        let mut usage = Usage::from_anthropic(10, 5, Some(900), Some(90), Some(90)).unwrap();
        assert_eq!(usage.prompt_tokens, 1000);
        let parts = (usage.cached_tokens, usage.cache_write_tokens);
        let split = (parts, usage.cache_write_1h_tokens);
        assert_eq!(split, ((Some(900), Some(90)), Some(90)));
        assert_eq!(
            Usage::from_anthropic(u64::MAX, 5, Some(1), None, None),
            None
        );
        let cost: Cost = log(
            json!({"input_usd_per_million":1.0,"output_usd_per_million":2.0,
            "cache_read_usd_per_million":0.1,"cache_write_usd_per_million":2.0}),
        );
        // 10 uncached * 1 + 900 read * 0.1 + 90 write * 2 + 5 out * 2.
        let expected = (10.0 + 90.0 + 180.0 + 10.0) / 1_000_000.0;
        let hour = Some(CacheTtl::OneHour);
        assert_eq!(usage.estimate(&cost, hour), Some(expected));
        // Writes of the other TTL have another price: the cost is unknown.
        assert_eq!(usage.estimate(&cost, Some(CacheTtl::FiveMinutes)), None);
        usage.cache_write_1h_tokens = None;
        assert_eq!(usage.estimate(&cost, hour), None);

        // Cold, the 1000 of the prompt are all input, or all written where
        // the provider is asked to keep them; the output is not counted.
        assert_eq!(usage.cold(&cost, None), Some(1000.0 / 1_000_000.0));
        assert_eq!(usage.cold(&cost, hour), Some(2000.0 / 1_000_000.0));
        let five = usage.cold(&cost, Some(CacheTtl::FiveMinutes));
        assert_eq!(five, Some(2000.0 / 1_000_000.0));

        // A write with no rate is a price nobody knows.
        let bare: Cost = log(json!({"input_usd_per_million":1.0,"output_usd_per_million":2.0}));
        assert_eq!(usage.cold(&bare, hour), None);
        assert_eq!(usage.cold(&bare, None), Some(1000.0 / 1_000_000.0));
    }

    #[test]
    fn a_total_costs_what_each_response_cost_when_it_was_recorded() {
        assert_eq!(total(&[]).money(), None);
        let (paid, estimated) = ((priced(Some(0.5)), Some(9.0)), (priced(None), Some(0.25)));
        let unpriced = (priced(None), None);
        let money = |responses: &[_]| total(responses).money();
        let both = [paid, estimated];
        assert_eq!(money(&both[..1]).as_deref(), Some("$0.50"));
        // An estimate is named as one: never folded into the price the
        // provider gave.
        assert_eq!(money(&both).as_deref(), Some("$0.75"));
        let mixed = [&both[..], &[unpriced]].concat();
        assert_eq!(money(&mixed).as_deref(), Some("$0.75 · 1 unknown"));
        let split = total(&mixed);
        assert_eq!(
            (
                split.reported,
                split.included,
                split.estimated,
                split.unknown
            ),
            (1, 0, 1, 1)
        );
        assert_eq!(split.unpriced_tokens, 11);
        assert!(!split.unmetered);

        let mut failed = UsageTotal::default();
        failed.count(&Attempt {
            error: Some("ConnectFailed".into()),
            ..Default::default()
        });
        assert!(failed.unmetered);
        assert_eq!(failed.unknown, 1);
        assert_eq!(failed.unpriced_tokens, 0);
        // Spent but never counted is no price either.
        let unknown = total(&[(priced(Some(1.0)), None), (None, None)]);
        assert_eq!(unknown.money().as_deref(), Some("$1.00 · 1 unknown"));
        assert_eq!(unknown.unpriced_tokens, 0);
        assert!(unknown.unmetered);
        // A response nobody priced at all is unknown spend, and the total
        // says so rather than showing nothing.
        assert_eq!(
            total(&[(priced(None), None)]).money().as_deref(),
            Some("1 unknown")
        );
    }

    #[test]
    fn a_zero_is_a_hole_on_a_metered_provider_and_the_truth_on_a_plan() {
        let usage = |prompt: u64, completion: u64, cost: f64| {
            Some(json!({"prompt_tokens":prompt,"completion_tokens":completion,"cost":cost}))
        };
        let class = |usage: Option<Value>, estimate: Option<f64>, billing: Billing| {
            let mut total = UsageTotal {
                billing,
                ..UsageTotal::default()
            };
            total.add(usage.map(log), estimate);
            let class = match (
                total.reported,
                total.included,
                total.estimated,
                total.unknown,
            ) {
                (1, 0, 0, 0) => Price::Reported,
                (0, 1, 0, 0) => Price::Included,
                (0, 0, 1, 0) => Price::Estimated,
                (0, 0, 0, 1) => Price::Unknown,
                other => panic!("{other:?}"),
            };

            (class, total.money(), total.estimated_usd)
        };
        let metered = Billing::Metered;
        let plan = Billing::Plan;

        // The provider accounts for the request with a zero: on a provider
        // that charges by the token that is a hole, and the estimate recorded
        // with the response is the price.
        let hole = (usage(1_000, 40, 0.0), Some(0.0004));
        assert_eq!(class(hole.0.clone(), hole.1, metered).0, Price::Estimated);
        // With no rates to fall back on a zero is no price at all.
        let unpriced = class(hole.0.clone(), None, metered);
        assert_eq!(
            (unpriced.0, unpriced.1.as_deref()),
            (Price::Unknown, Some("1 unknown"))
        );
        // Nothing spent and nothing charged is the provider's own `$0.00`.
        let free = class(usage(0, 0, 0.0), Some(0.0004), metered);
        assert_eq!(
            (free.0, free.1.as_deref()),
            (Price::Included, Some("$0.00"))
        );
        // A real price above zero is untouched by the estimate beside it.
        let real = class(usage(1_000, 40, 0.5), Some(9.0), metered);
        assert_eq!(
            (real.0, real.1.as_deref()),
            (Price::Reported, Some("$0.50"))
        );

        // A plan charges nothing by the token: its zero is exact, and it has
        // no dollars at all, so an estimate beside it is never used.
        let planned = class(usage(1_000, 40, 0.0), Some(0.0004), plan);
        assert_eq!(
            (planned.0, planned.1, planned.2),
            (Price::Included, None, 0.0)
        );
        let unpriced_plan = class(None, Some(0.0004), plan);
        assert_eq!((unpriced_plan.0, unpriced_plan.1), (Price::Estimated, None));
    }

    #[test]
    fn a_response_is_priced_once_and_its_class_is_its_billings() {
        for (prompt, completion, spent) in [
            (0, 0, false),
            (0, 1, true),
            (1, 0, true),
            (u64::MAX, 1, true),
            (1, u64::MAX, true),
        ] {
            let usage = json!({"prompt_tokens": prompt, "completion_tokens": completion,
                "cost": 0.0});
            let metered = price(Some(log(usage.clone())), Some(0.125), Billing::Metered);
            let plan = price(Some(log(usage)), Some(0.125), Billing::Plan);
            let class = match spent {
                true => (Price::Estimated, 0.125),
                false => (Price::Included, 0.0),
            };

            assert_eq!(metered, class, "{prompt}/{completion}");
            assert_eq!(plan, (Price::Included, 0.0), "{prompt}/{completion}");
        }
        // No usage at all is no price unless a rate gave one, whatever the
        // bill.
        for billing in [Billing::Metered, Billing::Plan] {
            assert_eq!(price(None, None, billing), (Price::Unknown, 0.0));
            assert_eq!(price(None, Some(3.0), billing), (Price::Estimated, 3.0));
        }
        // A cost nobody could have meant is not a price either.
        let nan = Usage {
            cost_usd: Some(f64::NAN),
            ..log(json!({"prompt_tokens": 10, "completion_tokens": 1, "cost": 0.5}))
        };
        assert_eq!(
            price(Some(nan), None, Billing::Metered),
            (Price::Unknown, 0.0)
        );
    }
}
