//! Token counts as providers report them, their totals, and a local cost
//! estimate. Never a bill.
use crate::error::{Error, Result};
use crate::json::Int;
use crate::model::CacheTtl;
use crate::record::Attempt;
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
    /// Whether the reported cost is a price: a provider's zero against
    /// non-zero tokens is a hole in its accounting, not a free request.
    pub fn reports_cost(&self) -> bool {
        self.cost_usd.is_some_and(|cost| {
            cost != 0.0 || (self.prompt_tokens == 0 && self.completion_tokens == 0)
        })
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
    /// Sum of the costs of the responses that had one: the provider's, else
    /// the estimate recorded with it.
    pub cost_usd: f64,
    /// Some response had a cost, some had an estimate, some had none.
    pub priced: bool,
    pub estimated: bool,
    /// Some cost is unknown: a response had none, or a failed exchange may
    /// have spent more than it metered. `cost_usd` is then a lower bound.
    pub unpriced: bool,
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
            cost_usd: 0.0,
            priced: false,
            estimated: false,
            unpriced: false,
            unpriced_tokens: 0,
            unmetered: false,
            encode: Rate::default(),
            decode: Rate::default(),
        }
    }
}
impl UsageTotal {
    /// Counts an attempt's metering and its potentially unmetered failure suffix.
    pub fn count(&mut self, attempt: &Attempt) {
        let cancelled = attempt.error.as_deref() == Some(Error::CANCELLED);

        if attempt.error.is_some() && !(cancelled && attempt.usage.is_some()) {
            self.unmetered = true;
        }

        attempt.count(self);
    }

    /// Adds one response's usage, and the cost estimated for it when it was
    /// recorded. Recorded usage gets the same checks as usage fresh from the
    /// wire.
    pub(crate) fn add(&mut self, usage: Option<Usage>, estimate: Option<f64>) {
        let usage = usage.map(Usage::sanitize);
        self.last = usage;
        let Some(usage) = usage else {
            self.complete = false;
            self.unpriced = true;
            self.unmetered = true;
            return;
        };
        let sane = |cost: &f64| cost.is_finite() && (0.0..=1_000_000.0).contains(cost);
        let estimate = estimate.filter(sane).map(|cost| (cost, true));
        // A reported zero against non-zero tokens prices nothing: the
        // estimate recorded with the response takes its place, so the total
        // never reads `$0.00` for a request that spent tokens.
        let reported = usage
            .cost_usd
            .filter(|_| usage.reports_cost())
            .map(|cost| (cost, false));
        match reported.or(estimate) {
            Some((cost, estimated)) => {
                self.cost_usd += cost;
                self.priced = true;
                self.estimated |= estimated;
            }
            None => {
                self.unpriced = true;

                let tokens = usage.prompt_tokens.saturating_add(usage.completion_tokens);
                self.unpriced_tokens = self.unpriced_tokens.saturating_add(tokens);
            }
        }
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
    pub(crate) fn timed(&mut self, speed: Speed) {
        self.encode.add(speed.encode.unwrap_or_default());
        self.decode.add(speed.decode.unwrap_or_default());
    }
    /// The cost so far: `$X` when every price is known and no failure may
    /// have left spend unmeasured; `≥ $X` when some response had no price or
    /// a failed exchange may have, so the sum is a lower bound. Nothing when
    /// no response had a price.
    pub fn cost(&self) -> Option<String> {
        money(self.cost_usd, self.priced, self.unpriced)
    }
}
/// A spend as a person reads it: `dollars`, and `≥ ` where some of it had no
/// price, so the sum is only a lower bound. Nothing where no part of it had
/// one. The one form of a price, for a status line and for `lh stats` alike.
pub fn money(cost_usd: f64, priced: bool, unpriced: bool) -> Option<String> {
    let dollars = dollars(cost_usd);
    match (priced, unpriced) {
        (false, _) => None,
        (true, true) => Some(format!("≥ {dollars}")),
        (true, false) => Some(dollars),
    }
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
            Some(above) if prompt_tokens > u64::from(above.tokens.0) => Self {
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
        let above = self
            .above
            .is_none_or(|above| above.tokens.valid() && self.rates(u64::MAX).valid());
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
            assert_eq!(total.cost().as_deref(), Some("$0.25"));
        }
    }

    #[test]
    fn a_prompt_past_the_tier_prices_the_whole_request_at_its_rates() {
        let mut cost: Cost = log(
            json!({"input_usd_per_million":1.0,"output_usd_per_million":5.0,
            "cache_read_usd_per_million":0.1,"cache_write_usd_per_million":2.0,
            "above":{"tokens":100,"input_usd_per_million":5.0,"output_usd_per_million":25.0,
                "cache_read_usd_per_million":0.5}}),
        );
        for (tokens, valid) in [
            (0, false),
            (1, true),
            (1_000_000_000, true),
            (1_000_000_001, false),
        ] {
            let mut constructed = cost;
            constructed.above.as_mut().unwrap().tokens = Int(tokens);
            assert_eq!(constructed.valid(), valid, "threshold {tokens}");
        }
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
        assert_eq!(total(&[]).cost(), None);
        let (paid, estimated) = ((priced(Some(0.5)), Some(9.0)), (priced(None), Some(0.25)));
        let unpriced = (priced(None), None);
        let cost = |responses: &[_]| total(responses).cost();
        let both = [paid, estimated];
        assert_eq!(cost(&both[..1]).as_deref(), Some("$0.50"));
        assert_eq!(cost(&both).as_deref(), Some("$0.75"));
        let floor = [&both[..], &[unpriced]].concat();
        assert_eq!(cost(&floor).as_deref(), Some("≥ $0.75"));
        let split = total(&floor);
        assert_eq!(split.unpriced_tokens, 11);
        assert!(!split.unmetered);
        let mut failed = UsageTotal::default();
        failed.count(&Attempt {
            error: Some("ConnectFailed".into()),
            ..Default::default()
        });
        assert!(failed.unmetered);
        assert_eq!(failed.unpriced_tokens, 0);
        // Spent but never counted is no price either.
        let unknown = total(&[(priced(Some(1.0)), None), (None, None)]);
        assert_eq!(unknown.cost().as_deref(), Some("≥ $1.00"));
        assert_eq!(unknown.unpriced_tokens, 0);
        assert!(unknown.unmetered);
        assert_eq!(total(&[(priced(None), None)]).cost(), None);
    }

    #[test]
    fn a_zero_cost_against_real_tokens_takes_the_recorded_estimate() {
        let usage = |prompt: u64, completion: u64, cost: f64| {
            Some(json!({"prompt_tokens":prompt,"completion_tokens":completion,"cost":cost}))
        };
        for (usage, estimate, cost) in [
            // The provider accounts for the request with a zero: the estimate
            // recorded with it is the price, and the total says so.
            (usage(1_000, 40, 0.0), Some(0.0004), Some("$0.0004")),
            // With no rates to fall back on, a zero is no price at all, never
            // a free request.
            (usage(1_000, 40, 0.0), None, None),
            // Nothing spent and nothing charged is the provider's own `$0.00`.
            (usage(0, 0, 0.0), Some(0.0004), Some("$0.00")),
            // A real price above zero is untouched by the estimate beside it.
            (usage(1_000, 40, 0.5), Some(9.0), Some("$0.50")),
        ] {
            assert_eq!(total(&[(usage, estimate)]).cost().as_deref(), cost);
        }
    }

    #[test]
    fn a_spend_is_written_one_way_and_says_when_it_is_a_floor() {
        // Another crate's report of a spend reads exactly as a status line's:
        // the same dollars, the same `≥` for a price nobody reported.
        for (cost, priced, unpriced, text) in [
            (0.0, false, false, None),
            (0.0, false, true, None),
            (0.0, true, false, Some("$0.00")),
            (0.005, true, true, Some("≥ $0.01")),
            (12.346, true, false, Some("$12.35")),
            (1234.5, true, false, Some("$1234.50")),
        ] {
            assert_eq!(money(cost, priced, unpriced).as_deref(), text, "{cost}");
        }
    }

    #[test]
    fn zero_cost_checks_do_not_add_untrusted_token_counts() {
        for (prompt, completion, free) in [
            (0, 0, true),
            (0, 1, false),
            (1, 0, false),
            (u64::MAX, 1, false),
            (1, u64::MAX, false),
            (u64::MAX, u64::MAX, false),
        ] {
            let usage =
                json!({"prompt_tokens": prompt, "completion_tokens": completion, "cost": 0.0});
            assert_eq!(Usage::parse(&usage).unwrap().reports_cost(), free);
            let total = total(&[(Some(usage), Some(0.125))]);
            assert_eq!(total.prompt, prompt);
            assert_eq!(total.completion, completion);
            let cost = if free { "$0.00" } else { "$0.13" };
            assert_eq!(total.cost().as_deref(), Some(cost));
            assert_eq!(total.estimated, !free);
        }
    }
}
