//! The records a session log holds: what a turn, an attempt, a policy
//! decision, a frame, and their outcome say, and whether each may be written.
//! Reading and writing the log itself is the host's, and so is the provider
//! state each reply is checked against.
use crate::{
    argv::{self, Shell},
    conversation::{Message, PROMPT_LIMIT, Role},
    error::{Error, Result},
    model::{CacheTtl, Dialect, Effort, Wire},
    policy::{Action, Approval},
    text,
    time::{Stretch, Wall},
    url::Url,
    usage::{Rate, Speed, Usage, UsageTotal},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// A failure's facts in one line, cut to this many bytes.
pub const DETAIL_LIMIT: usize = 4096;
/// The most bytes of a policy record's `why`.
pub const WHY_LIMIT: usize = 8192;
/// Most agent profile descriptions a settings record holds.
pub const AGENT_DESCRIPTIONS_LIMIT: usize = 256;
/// Most total bytes of agent profile descriptions (names and values).
pub const AGENT_DESCRIPTIONS_BYTES_LIMIT: usize = 64 * 1024;
/// The most running agents a session may allow at once.
pub const AGENT_MAX_LIMIT: u32 = 1024;

/// Parent dispatch identity. The session tree identifies the parent; the
/// durable policy-batch boundary disambiguates call IDs reused after an edit.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Dispatch {
    pub turn: u64,
    pub tool_call_id: String,
    pub parent_bytes: u64,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum InputOrigin {
    #[default]
    View,
    Parent {
        dispatch: Dispatch,
    },
    /// The owner of the sessions, for agents this session started: how
    /// their turns ended while it did not wait for them.
    Children,
}
impl InputOrigin {
    pub fn is_view(&self) -> bool {
        matches!(self, Self::View)
    }
    pub fn valid(&self) -> bool {
        match self {
            Self::View | Self::Children => true,
            Self::Parent { dispatch } => dispatch.valid(),
        }
    }
}
impl Dispatch {
    pub(crate) fn valid(&self) -> bool {
        self.turn > 0 && self.parent_bytes > 0 && text::valid(&self.tool_call_id, 256)
    }
}

/// The policy decision for one call, written before its result.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyRecord {
    pub tool_call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpRecord>,
    /// The profile of the child an `agent` call sends a message to: the
    /// text its rules match. Waiting and stopping have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub decision: Option<Action>,
    /// The layer that decided, as the grant in force numbers it: 0 is the
    /// session's own, and the only one that decides. A log written before
    /// the layers above stopped voting may name a deeper one.
    #[serde(default, skip_serializing_if = "is_own")]
    pub layer: u32,
    /// The number from 1 of that layer's rule that decided, if one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<u32>,
    /// Which rule decided and how, as `policy::describe` says it, with a
    /// program's reason for an ask; none when no rule was consulted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    pub approval: Option<Approval>,
    /// Every input the call was given, frozen before the decision: the
    /// name it gave and the value that name meant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loads: Vec<crate::value::Load>,
}
/// What an `mcp` call asks of which server: a list without a tool, a
/// description without arguments, else a call, with `arguments` or the
/// stored output that `load` names holding them.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct McpRecord {
    pub server: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<String>,
}

/// What a turn runs with besides the frame: the session's name, the profile
/// and effort (profile default or override) that answer, optionally the
/// shells, all of them, in place of the header's, and what the person turned
/// off.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub name: Option<String>,
    pub profile: String,
    pub effort: Option<Effort>,
    pub shells: Option<Vec<Shell>>,
    /// The model the session runs on instead of its profile's, as a name of
    /// the owner's configuration. None means the profile's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// What the person turned off for this conversation of what its grant
    /// holds, by the tool it is of: MCP servers under `mcp`, the profiles
    /// a child may run with under `agent`. The grant is as it was, and so
    /// is every other session.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub off: BTreeMap<String, BTreeSet<String>>,
    /// One-line descriptions of agent profiles this session may start, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agent_descriptions: BTreeMap<String, String>,
    /// The model this session's sub-agents run on instead of their profile's
    /// own, as a name of the owner's configuration. None means the profile's
    /// own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_model: Option<String>,
    /// The effort this session's sub-agents run at instead of their entry's
    /// and profile's own. None means the profile's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_effort: Option<Effort>,
    /// How many agents of this session's whole tree may run at once,
    /// overriding the profile's `max_running_agents`. None means the
    /// profile's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_max: Option<u32>,
}

/// One thing a conversation has of a tool, turned `on` or off: the MCP
/// server `name` of `mcp`, the profile `name` of `agent`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Switch {
    pub tool: String,
    pub name: String,
    pub on: bool,
}

impl Settings {
    pub fn valid(&self) -> bool {
        let applies = self.shells.as_deref().is_none_or(argv::kept);
        let switched = |(tool, names): (&String, &BTreeSet<String>)| {
            let named = names.iter().all(|name| text::valid_label(name));

            matches!(tool.as_str(), "mcp" | "agent") && named && !names.is_empty()
        };

        let described = |(name, desc): (&String, &String)| {
            text::valid_label(name) && text::valid_description(desc)
        };
        let description_bytes: usize = self
            .agent_descriptions
            .iter()
            .map(|(name, desc)| name.len() + desc.len())
            .sum();

        applies
            && self.name.as_deref().is_none_or(text::valid_label)
            && text::valid_label(&self.profile)
            && self.off.iter().all(switched)
            && self.agent_descriptions.len() <= AGENT_DESCRIPTIONS_LIMIT
            && description_bytes <= AGENT_DESCRIPTIONS_BYTES_LIMIT
            && self.agent_descriptions.iter().all(described)
            && self
                .agent_model
                .as_deref()
                .is_none_or(|model| text::valid(model, 256))
            && self
                .agent_max
                .is_none_or(|max| (1..=AGENT_MAX_LIMIT).contains(&max))
    }

    /// Whether the person turned `name` of `tool` off.
    pub fn off(&self, tool: &str, name: &str) -> bool {
        self.off.get(tool).is_some_and(|off| off.contains(name))
    }

    /// Turns one thing on or off. Nothing is kept of a tool all of which
    /// is on, so the same choices are the same settings.
    pub fn switch(&mut self, switch: &Switch) {
        let Switch { tool, name, on } = switch;

        if !on {
            self.off
                .entry(tool.clone())
                .or_default()
                .insert(name.clone());
        } else if let Some(off) = self.off.get_mut(tool) {
            off.remove(name);

            if off.is_empty() {
                self.off.remove(tool);
            }
        }
    }
}
/// Where requests go, how, and everything they carry besides the messages,
/// as the profile gave it when the frame was written: requests use the
/// newest frame, never the configuration as it is now, so an edit to the
/// file cannot break the cached prefix. Tools are as lh builds them, before
/// any wire's form, and before the shell tool says what commands run
/// through: that is the session's, and each request adds it as it is then.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Frame {
    pub endpoint: String,
    pub wire: Wire,
    #[serde(default, skip_serializing_if = "Dialect::is_standard")]
    pub dialect: Dialect,
    pub model: String,
    pub max_tokens: Option<u32>,
    pub instructions: String,
    pub tools: Vec<Value>,
    pub extra_body: Option<Map<String, Value>>,
    pub cache_ttl: Option<CacheTtl>,
}
impl Frame {
    pub fn valid(&self) -> bool {
        let named = |tool: &Value| tool.get("name").is_some_and(Value::is_string);
        Url::endpoint(&self.endpoint).is_ok()
            && self.dialect.valid_for(self.wire)
            && text::valid(&self.model, 256)
            && self.instructions.len() <= PROMPT_LIMIT
            && self.max_tokens != Some(0)
            && self.tools.iter().all(named)
    }
    pub fn system(&self) -> Message {
        Message::text(Role::System, self.instructions.trim_end().to_owned())
    }

    pub fn tool(&self, name: &str) -> Option<&Value> {
        (self.tools.iter()).find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
    }
    /// Why a call of `name` cannot run, in words for the model: none of
    /// the tools is named so.
    pub fn unknown(&self, name: &str) -> Option<String> {
        let names = self.tools.iter().filter_map(|tool| tool["name"].as_str());
        let names: Vec<_> = names.collect();

        if names.contains(&name) {
            return None;
        }

        Some(match names.as_slice() {
            [] => format!("unknown tool {name:?}; there are no tools"),
            [only] => format!("unknown tool {name:?}; the only tool is {only}"),
            [first @ .., last] => {
                let first = first.join(", ");
                format!("unknown tool {name:?}; the tools are {first} and {last}")
            }
        })
    }
}
/// Whether a request answers the user, prepares a context checkpoint, or
/// keeps the prefix a provider caches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    #[default]
    Reply,
    Summary,
    Warm,
}

impl Purpose {
    pub fn is_reply(&self) -> bool {
        matches!(self, Self::Reply)
    }
}

/// One HTTP exchange with the model, as raw facts: never content, a key, or
/// a header. `retry_ms` is set when another attempt follows. `output_ms` is
/// when the stream's output first and last grew, since the attempt began, and
/// `answer_ms` the same for the answer alone. `body_sha256` is a short hash
/// of the request body: two requests that share a prefix share it, so a
/// cache hit or a prefix break is auditable.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Attempt {
    /// What the request was for: a reply, a compaction summary, or a warm.
    #[serde(default, skip_serializing_if = "Purpose::is_reply")]
    pub purpose: Purpose,
    pub attempt: u32,
    pub http_status: u16,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    pub bytes: usize,
    pub ms: u64,
    pub retry_ms: Option<u64>,
    pub output_ms: Option<Stretch>,
    pub answer_ms: Option<Stretch>,
    pub usage: Option<Usage>,
    /// The server's own timing, from llama.cpp.
    pub timings: Option<Speed>,
    /// Absent only in the redacted wire form; canonical metadata requires it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body_sha256: String,
    /// Replies whose thinking the body left out: their provider state did
    /// not go, or history before them changed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unsent_thinking: usize,
    /// The cost at the rates of the profile in use, when the provider
    /// reported none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd_estimate: Option<f64>,
    /// What the prompt alone costs at those rates with none of it cached:
    /// about what the next request costs once the provider's cache has let
    /// go of this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cold_usd_estimate: Option<f64>,
    /// When the exchange ended, on the wall: a provider's own records are
    /// found by it. Its cache is not counted from it but from when it got the
    /// prefix, which is `ms` before this.
    /// A log from before it was kept has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_unix_ms: Option<Wall>,
}
fn is_own(layer: &u32) -> bool {
    *layer == 0
}
fn is_zero(count: &usize) -> bool {
    *count == 0
}
impl Attempt {
    /// Validate canonical attempt metadata, as session readers and writers
    /// do. A failed attempt may carry usage: a reply decoded whole and then
    /// refused, or cancelled late, was still billed.
    pub fn valid(&self) -> bool {
        let server = |rate: Option<Rate>| rate.is_none_or(|rate| !rate.measured);
        let timings = self
            .timings
            .is_none_or(|t| server(t.encode) && server(t.decode));
        valid_failure(&self.error, &self.detail, &self.at)
            && self.attempt > 0
            && timings
            && [self.cost_usd_estimate, self.cold_usd_estimate]
                .iter()
                .flatten()
                .all(|cost| cost.is_finite() && *cost >= 0.0)
            && self.body_sha256.len() == 16
            && self.body_sha256.bytes().all(|b| b.is_ascii_hexdigit())
    }
    /// The server's timing, else decode measured from the stream. Reasoning
    /// counted apart may be hidden, generated before the answer streams, so
    /// only the answer and its tokens are timed. A span under a second is
    /// a burst, not a measurement, and yields no rate.
    pub(crate) fn speed(&self) -> Speed {
        let server = self.timings.unwrap_or_default();
        let measured = self.usage.and_then(|usage| {
            let (tokens, shown) = match usage.reasoning_tokens {
                Some(reasoning) => (
                    usage.completion_tokens.saturating_sub(reasoning),
                    self.answer_ms?,
                ),
                None => (usage.completion_tokens, self.output_ms?),
            };
            // The first token arrives as the timing starts.
            crate::usage::Rate::measured(tokens.saturating_sub(1), shown.ms())
        });
        Speed {
            decode: server.decode.or(measured),
            ..server
        }
    }
    /// What it adds to `total`: the tokens and speed of a reply, or of one
    /// that failed after its usage arrived; or, for one that failed after
    /// output began without it, tokens spent but never counted.
    pub(crate) fn count(&self, total: &mut UsageTotal) {
        // A cancel that carries usage reports what it spent; one without usage
        // is unknown, and a broken or refused response may have metered only
        // part of its output. Both mark the total incomplete.
        let last = total.last;
        let cancelled = self.error.as_deref() == Some(Error::CANCELLED);
        if self.error.is_some() && !(cancelled && self.usage.is_some()) {
            total.complete = false;
            // What it spent is not pinned down: it may have metered less than
            // it used, so its spend is unknown like a price nobody gave.
            total.unknown += 1;
        }
        if self.error.is_none() || self.usage.is_some() {
            total.add(self.usage, self.cost_usd_estimate);
            total.timed(self.speed());
        } else if self.output_ms.is_some() {
            total.add(None, None);
        }
        if self.purpose == Purpose::Summary {
            total.last = last;
        }
    }
}
/// How a record or event names a failure: `error`, the name scripts match;
/// then `detail`, its facts in one line, when it has any, and `at`, where in
/// lh it was made.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Failure {
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}
impl Failure {
    pub fn of<T>(result: &Result<T>) -> Self {
        let Err(error) = result else {
            return Self::default();
        };
        let detail = error.to_string();
        Self {
            error: Some(error.name().into()),
            detail: (!error.facts().is_empty()).then(|| text::prefix(&detail, DETAIL_LIMIT).into()),
            at: Some(error.location().to_string()),
        }
    }
}
/// A record's `error`, `detail`, and `at`, as a failure names them.
pub(crate) fn valid_failure(
    error: &Option<String>,
    detail: &Option<String>,
    at: &Option<String>,
) -> bool {
    match error {
        None => detail.is_none() && at.is_none(),
        Some(error) => {
            text::valid(error, 64)
                && error.bytes().all(|b| b.is_ascii_alphanumeric())
                && detail
                    .as_deref()
                    .is_none_or(|d| text::valid(d, DETAIL_LIMIT))
                && at.as_deref().is_none_or(|at| text::valid(at, 256))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn real_attempts_keep_metering_even_when_the_reply_fails() {
        let usage: Usage = serde_json::from_value(json!({
            "prompt_tokens": 100, "completion_tokens": 1, "cost": 0.25
        }))
        .unwrap();
        for (error, metered, complete, money) in [
            (None, true, true, Some("$0.25")),
            (Some("Cancelled"), true, true, Some("$0.25")),
            // A reply that broke after it metered may have spent more than
            // it said: its spend is unknown, and the price it gave stands.
            (
                Some("IncompleteResponse"),
                true,
                false,
                Some("$0.25 · 1 unknown"),
            ),
            (
                Some("IncompleteStream"),
                true,
                false,
                Some("$0.25 · 1 unknown"),
            ),
            (Some("Cancelled"), false, false, Some("1 unknown")),
            (Some("ConnectFailed"), false, false, Some("1 unknown")),
        ] {
            let attempt = Attempt {
                error: error.map(Into::into),
                usage: metered.then_some(usage),
                ..Attempt::default()
            };
            let mut total = UsageTotal::default();
            total.count(&attempt);
            assert_eq!(total.complete, complete, "{error:?}");
            assert_eq!(total.money().as_deref(), money, "{error:?}");
            assert_eq!(total.prompt, if metered { 100 } else { 0 });
            assert_eq!(total.completion, u64::from(metered));
        }
    }

    #[test]
    fn an_attempt_says_when_it_ended_as_a_number_or_not_at_all() {
        // A log from before the end was kept has no such field.
        let old = serde_json::to_value(Attempt::default()).unwrap();
        assert!(old.get("ended_unix_ms").is_none());
        let read: Attempt = serde_json::from_value(old).unwrap();
        assert_eq!(read.ended_unix_ms, None);

        let ended = Attempt {
            ended_unix_ms: Some(Wall::from_millis(1_700_000_000_000)),
            ..Attempt::default()
        };
        let written = serde_json::to_value(&ended).unwrap();
        assert_eq!(written["ended_unix_ms"], json!(1_700_000_000_000u64));
        assert_eq!(serde_json::from_value::<Attempt>(written).unwrap(), ended);
    }

    #[test]
    fn attempt_purpose_serde_and_legacy_field_rejection() {
        let reply = Attempt::default();
        let encoded = serde_json::to_value(&reply).unwrap();
        assert!(encoded.get("purpose").is_none());
        let decoded: Attempt = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.purpose, Purpose::Reply);

        for (purpose, wire) in [(Purpose::Summary, "summary"), (Purpose::Warm, "warm")] {
            let attempt = Attempt {
                purpose,
                ..Attempt::default()
            };
            let encoded = serde_json::to_value(&attempt).unwrap();
            assert_eq!(encoded["purpose"], wire);
            let decoded: Attempt = serde_json::from_value(encoded).unwrap();
            assert_eq!(decoded.purpose, purpose);
        }

        let mut legacy = serde_json::to_value(Attempt::default()).unwrap();
        legacy["summary"] = json!(true);
        assert!(serde_json::from_value::<Attempt>(legacy).is_err());

        let legacy_result = json!({"status": "exited", "artifact": "old"});
        assert!(serde_json::from_value::<crate::conversation::ToolResult>(legacy_result).is_err());
    }

    #[test]
    fn an_attempt_whose_output_ends_before_it_begins_is_not_read() {
        let mut attempt = serde_json::to_value(Attempt::default()).unwrap();
        attempt["output_ms"] = json!([200, 900]);
        attempt["answer_ms"] = json!([300, 900]);
        let read: Attempt = serde_json::from_value(attempt.clone()).unwrap();
        assert_eq!(read.output_ms.map(|shown| shown.ms()), Some(700));
        assert_eq!(serde_json::to_value(&read).unwrap(), attempt);

        for field in ["output_ms", "answer_ms"] {
            let mut reversed = attempt.clone();
            reversed[field] = json!([900, 200]);
            assert!(
                serde_json::from_value::<Attempt>(reversed).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn settings_agent_descriptions_respect_count_byte_and_text_bounds() {
        let base = || Settings {
            name: None,
            profile: "lead".into(),
            effort: None,
            shells: None,
            model: None,
            off: BTreeMap::new(),
            agent_descriptions: BTreeMap::new(),
            agent_model: None,
            agent_effort: None,
            agent_max: None,
        };

        let mut at_count = base();
        for i in 0..AGENT_DESCRIPTIONS_LIMIT {
            at_count
                .agent_descriptions
                .insert(format!("p{i}"), "ok".into());
        }
        assert!(at_count.valid());
        at_count
            .agent_descriptions
            .insert("overflow".into(), "ok".into());
        assert!(!at_count.valid());

        let mut over_bytes = base();
        let chunk = "x".repeat(text::DESCRIPTION_LIMIT);
        for i in 0..65 {
            over_bytes
                .agent_descriptions
                .insert(format!("p{i:02}"), chunk.clone());
        }
        assert!(!over_bytes.valid());

        let mut bad_sep = base();
        bad_sep
            .agent_descriptions
            .insert("fast".into(), "a\u{2028}b".into());
        assert!(!bad_sep.valid());
    }
}
