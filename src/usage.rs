//! Token counts as providers report them, their totals, and a local cost
//! estimate. Never a bill.
use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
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
            reasoning_tokens: output
                .and_then(|d| d.get("reasoning_tokens"))
                .and_then(Value::as_u64),
            cost_usd: usage.get("cost").and_then(Value::as_f64),
        };
        Ok(usage.sanitize())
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
#[derive(Clone, Debug)]
pub struct UsageTotal {
    pub prompt: u64,
    pub completion: u64,
    /// Recorded cached-input reads; totals only, never per-response.
    pub cached: u64,
    /// Recorded explicit cache writes; totals only.
    pub cache_write: u64,
    /// Recorded reasoning output; totals only.
    pub reasoning: u64,
    pub last: Option<Usage>,
    /// Every response so far reported usage, and the sums did not overflow.
    pub complete: bool,
    /// Sum of provider-reported costs, while every response reported one.
    pub cost_usd: Option<f64>,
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
            reasoning: 0,
            last: None,
            complete: true,
            cost_usd: Some(0.0),
            encode: Rate::default(),
            decode: Rate::default(),
        }
    }
}
impl UsageTotal {
    /// Adds one response's usage. Recorded usage gets the same checks as
    /// usage fresh from the wire.
    pub fn add(&mut self, usage: Option<Usage>) {
        let usage = usage.map(Usage::sanitize);
        self.last = usage;
        let Some(usage) = usage else {
            self.complete = false;
            self.cost_usd = None;
            return;
        };
        match (
            self.prompt.checked_add(usage.prompt_tokens),
            self.completion.checked_add(usage.completion_tokens),
            self.cached.checked_add(usage.cached_tokens.unwrap_or(0)),
            self.cache_write
                .checked_add(usage.cache_write_tokens.unwrap_or(0)),
            self.reasoning
                .checked_add(usage.reasoning_tokens.unwrap_or(0)),
        ) {
            (Some(prompt), Some(completion), Some(cached), Some(cache_write), Some(reasoning)) => {
                self.prompt = prompt;
                self.completion = completion;
                self.cached = cached;
                self.cache_write = cache_write;
                self.reasoning = reasoning;
            }
            _ => self.complete = false,
        }
        self.cost_usd = self.cost_usd.zip(usage.cost_usd).map(|(a, b)| a + b);
    }
    pub fn timed(&mut self, speed: Speed) {
        self.encode.add(speed.encode.unwrap_or_default());
        self.decode.add(speed.decode.unwrap_or_default());
    }
    /// Provider-reported total, only when every recorded response reported cost.
    pub fn provider_cost(&self) -> Option<f64> {
        self.cost_usd
            .filter(|_| self.complete && self.last.is_some())
    }
    /// Estimated total from recorded token counts and profile rates. `None`
    /// when usage is incomplete or a reported cache component has no rate, so
    /// a missing price is never silently counted as zero.
    pub fn estimate(&self, cost: &Cost) -> Option<f64> {
        if !self.complete {
            return None;
        }
        let cached = self.cached.min(self.prompt);
        let write = self.cache_write.min(self.prompt.saturating_sub(cached));
        let uncached = self.prompt.saturating_sub(cached).saturating_sub(write);
        let mut total = uncached as f64 * cost.input_usd_per_million
            + self.completion as f64 * cost.output_usd_per_million;
        if cached > 0 {
            total += cached as f64 * cost.cache_read_usd_per_million?;
        }
        if write > 0 {
            total += write as f64 * cost.cache_write_usd_per_million?;
        }
        Some(total / 1_000_000.0)
    }
}
/// Local per-million-token USD rates for one profile, used only for a TUI
/// estimate when the provider does not report cost. Never a bill.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Cost {
    pub input_usd_per_million: f64,
    pub output_usd_per_million: f64,
    #[serde(default)]
    pub cache_read_usd_per_million: Option<f64>,
    #[serde(default)]
    pub cache_write_usd_per_million: Option<f64>,
}
impl Cost {
    pub fn valid(&self) -> bool {
        let valid = |rate: f64| rate.is_finite() && (0.0..=MAX_RATE).contains(&rate);
        let rates = [
            Some(self.input_usd_per_million),
            Some(self.output_usd_per_million),
            self.cache_read_usd_per_million,
            self.cache_write_usd_per_million,
        ];
        rates.into_iter().flatten().all(valid)
    }
}
const MAX_RATE: f64 = 1_000_000.0;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cache_tokens_are_sanitized_and_priced_when_rates_exist() {
        let cost = Cost {
            input_usd_per_million: 1.0,
            output_usd_per_million: 2.0,
            cache_read_usd_per_million: Some(0.1),
            cache_write_usd_per_million: Some(1.25),
        };
        let usage = |prompt, completion, cached, write| Usage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            cached_tokens: cached,
            cache_write_tokens: write,
            reasoning_tokens: None,
            cost_usd: None,
        };
        let mut total = UsageTotal::default();
        total.add(Some(usage(1000, 100, Some(400), Some(200))));
        // 400 uncached * 1 + 400 read * 0.1 + 200 write * 1.25 + 100 out * 2.
        let expected = (400.0 + 40.0 + 250.0 + 200.0) / 1_000_000.0;
        assert_eq!(total.estimate(&cost), Some(expected));

        // A reported component without a rate makes the estimate unavailable.
        let no_read = Cost {
            cache_read_usd_per_million: None,
            ..cost
        };
        assert_eq!(total.estimate(&no_read), None);

        // Counts that cannot be a breakdown of the prompt are dropped.
        let bad = usage(10, 1, Some(11), Some(1)).sanitize();
        assert_eq!(bad.cached_tokens, None);
        assert_eq!(bad.cache_write_tokens, None);
        let inconsistent = usage(10, 1, Some(6), Some(6)).sanitize();
        assert_eq!(inconsistent.cached_tokens, None);
        assert_eq!(inconsistent.cache_write_tokens, None);
    }

    #[test]
    fn reasoning_tokens_sum_over_a_turn() {
        let usage = |reasoning| Usage {
            prompt_tokens: 10,
            completion_tokens: 100,
            cached_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: reasoning,
            cost_usd: None,
        };
        let mut total = UsageTotal::default();
        total.add(Some(usage(Some(60))));
        total.add(Some(usage(None)));
        total.add(Some(usage(Some(20))));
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
}
