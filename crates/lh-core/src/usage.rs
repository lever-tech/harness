//! Token counts as providers report them, their totals, and a local cost
//! estimate. Never a bill.
use crate::error::{Error, Result};
use crate::json::Int;
use crate::wire::CacheTtl;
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
impl Usage {
    /// Usage as either wire reports it: chat's `prompt_tokens` or Responses'
    /// `input_tokens`, with cache counts as a breakdown of the prompt.
    pub fn parse(usage: &Value) -> Result<Self> {
        let get = |chat, responses| usage.get(chat).or(usage.get(responses));
        let count = |chat, responses| {
            let count = get(chat, responses).and_then(Value::as_u64);
            count.ok_or(Error::new("InvalidUsage"))
        };
        let details = get("prompt_tokens_details", "input_tokens_details");
        let detail = |name| details.and_then(|d| d.get(name)).and_then(Value::as_u64);
        let output = get("completion_tokens_details", "output_tokens_details");
        let usage = Self {
            prompt_tokens: count("prompt_tokens", "input_tokens")?,
            completion_tokens: count("completion_tokens", "output_tokens")?,
            cached_tokens: detail("cached_tokens"),
            cache_write_tokens: detail("cache_write_tokens"),
            cache_write_1h_tokens: None,
            reasoning_tokens: output
                .and_then(|d| d.get("reasoning_tokens"))
                .and_then(Value::as_u64),
            cost_usd: usage.get("cost").and_then(Value::as_f64),
        };
        Ok(usage.sanitize())
    }
    /// Claude's usage, whose `input_tokens` leaves out the cached part: the
    /// prompt is it plus the reads and writes.
    pub fn anthropic(usage: &Value) -> Result<Self> {
        let count = |name| usage.get(name).and_then(Value::as_u64);
        let input = count("input_tokens").ok_or(Error::new("InvalidUsage"))?;
        let read = count("cache_read_input_tokens");
        let write = count("cache_creation_input_tokens");
        let usage = Self {
            prompt_tokens: input
                .checked_add(read.unwrap_or(0))
                .and_then(|n| n.checked_add(write.unwrap_or(0)))
                .ok_or(Error::new("InvalidUsage"))?,
            completion_tokens: count("output_tokens").ok_or(Error::new("InvalidUsage"))?,
            cached_tokens: read,
            cache_write_tokens: write,
            cache_write_1h_tokens: (usage.get("cache_creation"))
                .and_then(|split| split.get("ephemeral_1h_input_tokens"))
                .and_then(Value::as_u64),
            reasoning_tokens: None,
            cost_usd: None,
        };
        Ok(usage.sanitize())
    }
    /// This response's cost at local rates, those of its prompt's size.
    /// `None` when a reported cache component has no rate, so a missing price
    /// is never counted as zero.
    /// With a `ttl`, the write rate is that TTL's, so writes of another TTL,
    /// or of one not reported, are unknown too.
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
    /// Whether the reported cost is a price: a provider's zero against
    /// non-zero tokens is a hole in its accounting, not a free request.
    pub fn reports_cost(&self) -> bool {
        self.cost_usd
            .is_some_and(|cost| cost != 0.0 || self.prompt_tokens + self.completion_tokens == 0)
    }
    /// A nonsensical reported cost is discarded, not propagated or guessed.
    /// Cache counts that exceed the prompt total are dropped as inconsistent,
    /// and so is a reasoning count that exceeds the output.
    pub fn sanitize(mut self) -> Self {
        let output = self.completion_tokens;
        self.reasoning_tokens = self.reasoning_tokens.filter(|&n| n <= output);
        let sane = |cost: &f64| cost.is_finite() && (0.0..=1_000_000.0).contains(cost);
        self.cost_usd = self.cost_usd.filter(sane);
        let (read, write) = (self.cached_tokens, self.cache_write_tokens);
        if read.unwrap_or(0).saturating_add(write.unwrap_or(0)) > self.prompt_tokens {
            self.cached_tokens = None;
            self.cache_write_tokens = None;
        }
        let write = self.cache_write_tokens;
        self.cache_write_1h_tokens =
            (self.cache_write_1h_tokens).filter(|&n| write.is_some_and(|w| n <= w));
        self
    }
    /// The same reply accounted twice. A provider may repeat the accounting
    /// exactly, or fill in a breakdown the first frame left out (OpenCode Go
    /// reports the cache counts only on the trailing frame). A repeat may add
    /// detail; it may not change a count already reported, which is a fault.
    pub fn refine(self, other: Self) -> Option<Self> {
        if self.prompt_tokens != other.prompt_tokens
            || self.completion_tokens != other.completion_tokens
        {
            return None;
        }
        let count = |first: Option<u64>, second: Option<u64>| match (first, second) {
            (Some(first), Some(second)) if first != second => None,
            (first, second) => Some(first.or(second)),
        };
        let cost = match (self.cost_usd, other.cost_usd) {
            (Some(first), Some(second)) if first != second => return None,
            (first, second) => first.or(second),
        };
        Some(Self {
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
            cached_tokens: count(self.cached_tokens, other.cached_tokens)?,
            cache_write_tokens: count(self.cache_write_tokens, other.cache_write_tokens)?,
            cache_write_1h_tokens: count(self.cache_write_1h_tokens, other.cache_write_1h_tokens)?,
            reasoning_tokens: count(self.reasoning_tokens, other.reasoning_tokens)?,
            cost_usd: cost,
        })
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
    pub fn measured(tokens: u64, ms: u64) -> Option<Self> {
        (tokens > 0 && ms >= MEASURED_MIN_MS).then_some(Self {
            tokens,
            ms,
            measured: true,
        })
    }
    pub fn add(&mut self, other: Rate) {
        self.tokens = self.tokens.saturating_add(other.tokens);
        self.ms = self.ms.saturating_add(other.ms);
        self.measured |= other.measured;
    }
    /// Tokens per second. A measured rate needs a second of output, since a
    /// stream arrives in bursts.
    pub fn per_second(&self) -> Option<f64> {
        let least = if self.measured { MEASURED_MIN_MS } else { 1 };
        (self.tokens > 0 && self.ms >= least).then(|| self.tokens as f64 * 1000.0 / self.ms as f64)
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
    /// Every response so far reported usage, and the sums did not overflow.
    pub complete: bool,
    /// Sum of the costs of the responses that had one: the provider's, else
    /// the estimate recorded with it.
    pub cost_usd: f64,
    /// Some response had a cost, some had an estimate, some had none.
    pub priced: bool,
    pub estimated: bool,
    pub unpriced: bool,
    /// Summed rates of the responses that reported or measured one.
    pub encode: Rate,
    pub decode: Rate,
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
            encode: Rate::default(),
            decode: Rate::default(),
        }
    }
}
impl UsageTotal {
    /// Adds one response's usage, and the cost estimated for it when it was
    /// recorded. Recorded usage gets the same checks as usage fresh from the
    /// wire.
    pub fn add(&mut self, usage: Option<Usage>, estimate: Option<f64>) {
        let usage = usage.map(Usage::sanitize);
        self.last = usage;
        let Some(usage) = usage else {
            self.complete = false;
            self.unpriced = true;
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
            None => self.unpriced = true,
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
    pub fn timed(&mut self, speed: Speed) {
        self.encode.add(speed.encode.unwrap_or_default());
        self.decode.add(speed.decode.unwrap_or_default());
    }
    /// Adds the cost of another session's responses, priced as they were.
    pub fn spent(&mut self, other: &UsageTotal) {
        self.cost_usd += other.cost_usd;
        self.priced |= other.priced;
        self.estimated |= other.estimated;
        self.unpriced |= other.unpriced;
    }
    /// The cost so far: `$X` when the responses had a price, `≥ $X` when
    /// some had none at all, so the sum is a lower bound. Nothing when no
    /// response had a price.
    pub fn cost(&self) -> Option<String> {
        let dollars = dollars(self.cost_usd);
        match (self.priced, self.unpriced) {
            (false, _) => None,
            (true, true) => Some(format!("≥ {dollars}")),
            (true, false) => Some(dollars),
        }
    }
}
/// Dollars, in cents from half of one (`$0.12`, `$3.40`, `$0.01`), and below
/// that down to the first digit that is not zero (`$0.002`, `$0.0004`). Every
/// amount is rounded up, never down, so a spend never reads as less than it
/// was and never as `$0.00`.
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
    /// The rates that price a request of `prompt_tokens`, with no tier.
    pub fn rates(&self, prompt_tokens: u64) -> Self {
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
        let cost = Cost {
            input_usd_per_million: 1.0,
            output_usd_per_million: 2.0,
            cache_read_usd_per_million: Some(0.1),
            cache_write_usd_per_million: Some(1.25),
            above: None,
        };
        let usage = |prompt, completion, cached, write| Usage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            cached_tokens: cached,
            cache_write_tokens: write,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
            cost_usd: None,
        };
        let reply = usage(1000, 100, Some(400), Some(200));
        // 400 uncached * 1 + 400 read * 0.1 + 200 write * 1.25 + 100 out * 2.
        let expected = (400.0 + 40.0 + 250.0 + 200.0) / 1_000_000.0;
        assert_eq!(reply.estimate(&cost, None), Some(expected));

        // A reported component without a rate makes the estimate unavailable.
        let no_read = Cost {
            cache_read_usd_per_million: None,
            ..cost
        };
        assert_eq!(reply.estimate(&no_read, None), None);

        // Counts that cannot be a breakdown of the prompt are dropped.
        let bad = usage(10, 1, Some(11), Some(1)).sanitize();
        assert_eq!(bad.cached_tokens, None);
        assert_eq!(bad.cache_write_tokens, None);
        let inconsistent = usage(10, 1, Some(6), Some(6)).sanitize();
        assert_eq!(inconsistent.cached_tokens, None);
        assert_eq!(inconsistent.cache_write_tokens, None);
    }

    #[test]
    fn a_prompt_past_the_tier_prices_the_whole_request_at_its_rates() {
        let above = Above {
            tokens: Int(100),
            input_usd_per_million: 5.0,
            output_usd_per_million: 25.0,
            cache_read_usd_per_million: Some(0.5),
            cache_write_usd_per_million: None,
        };
        let cost = Cost {
            input_usd_per_million: 1.0,
            output_usd_per_million: 5.0,
            cache_read_usd_per_million: Some(0.1),
            cache_write_usd_per_million: Some(2.0),
            above: Some(above),
        };
        for (tokens, valid) in [
            (0, false),
            (1, true),
            (1_000_000_000, true),
            (1_000_000_001, false),
        ] {
            let constructed = Cost {
                above: Some(Above {
                    tokens: Int(tokens),
                    ..above
                }),
                ..cost
            };
            assert_eq!(constructed.valid(), valid, "threshold {tokens}");
        }
        let usage = |prompt, cached, write| Usage {
            prompt_tokens: prompt,
            completion_tokens: 10,
            cached_tokens: cached,
            cache_write_tokens: write,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
            cost_usd: None,
        };
        // Below and at the threshold, the base rates; past it, `above`'s.
        let base = |prompt: u64| (prompt as f64 + 50.0) / 1_000_000.0;
        assert_eq!(usage(99, None, None).estimate(&cost, None), Some(base(99)));
        assert_eq!(
            usage(100, None, None).estimate(&cost, None),
            Some(base(100))
        );
        // 61 uncached * 5 + 40 read * 0.5 + 10 out * 25: cache reads count
        // toward the prompt's size.
        let past = (305.0 + 20.0 + 250.0) / 1_000_000.0;
        assert_eq!(usage(101, Some(40), None).estimate(&cost, None), Some(past));
        // `above` has no write rate, and none comes from the base.
        assert_eq!(
            usage(100, None, Some(1)).estimate(&cost, None),
            Some(151.0 / 1_000_000.0)
        );
        assert_eq!(usage(101, None, Some(1)).estimate(&cost, None), None);
        // `above` has no read rate either, and none comes from the base.
        let no_read = Cost {
            above: Some(Above {
                cache_read_usd_per_million: None,
                ..above
            }),
            ..cost
        };
        assert_eq!(usage(101, Some(40), None).estimate(&no_read, None), None);
    }

    #[test]
    fn reasoning_tokens_sum_over_a_turn() {
        let usage = |reasoning| Usage {
            prompt_tokens: 10,
            completion_tokens: 100,
            cached_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: reasoning,
            cost_usd: None,
        };
        let mut total = UsageTotal::default();
        total.add(Some(usage(Some(60))), None);
        total.add(Some(usage(None)), None);
        total.add(Some(usage(Some(20))), None);
        assert_eq!(total.reasoning, 80);
    }

    #[test]
    fn rates_come_from_llama_cpp_timings_and_sum_over_a_turn() {
        let timings = serde_json::json!({
            "cache_n": 900, "prompt_n": 120, "prompt_ms": 150.4,
            "predicted_n": 45, "predicted_ms": 1000.0, "predicted_per_second": 45.0
        });
        let speed = Speed::timings(&timings);
        let encode = Rate {
            tokens: 120,
            ms: 150,
            measured: false,
        };
        assert_eq!(speed.encode, Some(encode));
        assert_eq!(speed.encode.unwrap().per_second(), Some(800.0));
        assert_eq!(speed.decode.unwrap().per_second(), Some(45.0));
        assert_eq!(
            Speed::timings(&serde_json::json!({"prompt_n": -1})),
            Speed::default()
        );

        let mut total = UsageTotal::default();
        total.timed(speed);
        total.timed(Speed {
            encode: None,
            decode: Rate::measured(15, 1000),
        });
        assert_eq!(total.decode.per_second(), Some(30.0));
        assert!(
            total.decode.measured,
            "a measured part makes the sum measured"
        );
        let short = Rate {
            tokens: 30,
            ms: 600,
            measured: true,
        };
        assert_eq!(short.per_second(), None, "too short to measure");
        assert_eq!(Rate::measured(30, 600), None, "a burst is no rate");
        assert_eq!(Rate::measured(0, 5000), None, "nothing to time");
        assert_eq!(
            Rate::measured(30, 1000),
            Some(Rate {
                tokens: 30,
                ms: 1000,
                measured: true
            })
        );
        assert_eq!(
            Rate {
                measured: false,
                ..short
            }
            .per_second(),
            Some(50.0)
        );
    }

    #[test]
    fn reasoning_is_a_breakdown_of_the_output() {
        let chat = serde_json::json!({"prompt_tokens": 5, "completion_tokens": 9,
            "completion_tokens_details": {"reasoning_tokens": 7}});
        assert_eq!(Usage::parse(&chat).unwrap().reasoning_tokens, Some(7));
        let responses = serde_json::json!({"input_tokens": 5, "output_tokens": 9,
            "output_tokens_details": {"reasoning_tokens": 10}});
        assert_eq!(Usage::parse(&responses).unwrap().reasoning_tokens, None);
    }

    #[test]
    fn claude_usage_adds_the_cache_to_the_prompt_and_prices_its_ttl() {
        let usage = serde_json::json!({"input_tokens": 10, "output_tokens": 5,
            "cache_read_input_tokens": 900, "cache_creation_input_tokens": 90,
            "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 90}});
        let usage = Usage::anthropic(&usage).unwrap();
        assert_eq!(usage.prompt_tokens, 1000);
        let parts = (usage.cached_tokens, usage.cache_write_tokens);
        assert_eq!(
            (parts, usage.cache_write_1h_tokens),
            ((Some(900), Some(90)), Some(90))
        );
        let missing = serde_json::json!({"output_tokens": 5});
        assert_eq!(
            Usage::anthropic(&missing).unwrap_err().name(),
            "InvalidUsage"
        );
        let cost = Cost {
            input_usd_per_million: 1.0,
            output_usd_per_million: 2.0,
            cache_read_usd_per_million: Some(0.1),
            cache_write_usd_per_million: Some(2.0),
            above: None,
        };
        // 10 uncached * 1 + 900 read * 0.1 + 90 write * 2 + 5 out * 2.
        let expected = (10.0 + 90.0 + 180.0 + 10.0) / 1_000_000.0;
        assert_eq!(
            usage.estimate(&cost, Some(CacheTtl::OneHour)),
            Some(expected)
        );
        // Writes of the other TTL have another price: the cost is unknown.
        assert_eq!(usage.estimate(&cost, Some(CacheTtl::FiveMinutes)), None);
        let unsplit = Usage {
            cache_write_1h_tokens: None,
            ..usage
        };
        assert_eq!(unsplit.estimate(&cost, Some(CacheTtl::OneHour)), None);
    }

    #[test]
    fn a_total_costs_what_each_response_cost_when_it_was_recorded() {
        let usage = |cost_usd| Usage {
            prompt_tokens: 10,
            completion_tokens: 1,
            cached_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
            cost_usd,
        };
        let mut total = UsageTotal::default();
        assert_eq!(total.cost(), None);
        total.add(Some(usage(Some(0.5))), Some(9.0));
        assert_eq!(total.cost().as_deref(), Some("$0.50"));
        total.add(Some(usage(None)), Some(0.25));
        assert_eq!(total.cost().as_deref(), Some("$0.75"));
        total.add(Some(usage(None)), None);
        assert_eq!(total.cost().as_deref(), Some("≥ $0.75"));
        // Spent but never counted is no price either.
        let mut total = UsageTotal::default();
        total.add(Some(usage(Some(1.0))), None);
        total.add(None, None);
        assert_eq!(total.cost().as_deref(), Some("≥ $1.00"));
        let mut total = UsageTotal::default();
        total.add(Some(usage(None)), None);
        assert_eq!(total.cost(), None);
    }

    #[test]
    fn a_zero_cost_against_real_tokens_takes_the_recorded_estimate() {
        let usage = |prompt: u64, cost_usd| Usage {
            prompt_tokens: prompt,
            completion_tokens: 40,
            cached_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
            cost_usd,
        };
        // The provider accounts for the request with a zero: the estimate
        // recorded with it is the price, and the total says so.
        let mut total = UsageTotal::default();
        total.add(Some(usage(1_000, Some(0.0))), Some(0.0004));
        assert_eq!(total.cost().as_deref(), Some("$0.0004"));
        // With no rates to fall back on, a zero is no price at all, never a
        // free request.
        let mut total = UsageTotal::default();
        total.add(Some(usage(1_000, Some(0.0))), None);
        assert_eq!(total.cost(), None);
        // Nothing spent and nothing charged is the provider's own `$0.00`.
        let mut total = UsageTotal::default();
        total.add(
            Some(Usage {
                completion_tokens: 0,
                ..usage(0, Some(0.0))
            }),
            Some(0.0004),
        );
        assert_eq!(total.cost().as_deref(), Some("$0.00"));
        // A real price above zero is untouched by the estimate beside it.
        let mut total = UsageTotal::default();
        total.add(Some(usage(1_000, Some(0.5))), Some(9.0));
        assert_eq!(total.cost().as_deref(), Some("$0.50"));
    }

    #[test]
    fn a_child_without_a_price_makes_the_session_total_a_floor() {
        let usage = |cost_usd| Usage {
            prompt_tokens: 10,
            completion_tokens: 1,
            cached_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
            cost_usd,
        };
        let mut child = UsageTotal::default();
        child.add(Some(usage(Some(0.25))), None);
        let mut total = UsageTotal::default();
        total.spent(&child);
        assert_eq!(total.cost().as_deref(), Some("$0.25"));
        let mut unpriced = UsageTotal::default();
        unpriced.add(Some(usage(None)), None);
        total.spent(&unpriced);
        assert_eq!(total.cost().as_deref(), Some("≥ $0.25"));
    }
}
