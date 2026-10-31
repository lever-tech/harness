//! Numeric folds over actual records, not replayed/edited conversation totals.
use crate::{
    Error, RECORD_BYTES, RECORDS, ROWS, Result, hash,
    snapshot::{self, Frozen, Manifest},
};
use lh_core::{
    conversation::{Message, Prompt, Role, Status},
    record::{Attempt, Record, Warm},
    usage::Cost,
};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub fn header(bytes: &[u8]) -> Result<u64> {
    lh_host::session::parse_header(bytes).map_err(|error| {
        Error::new(match error.name() {
            "UnsupportedVersion" => "UnsupportedVersion",
            _ => "InvalidHeader",
        })
    })?;
    Ok(lh_host::session::VERSION)
}
fn add(a: &mut u64, b: u64) -> Result<()> {
    *a = a.checked_add(b).ok_or(Error::new("NumericOverflow"))?;
    Ok(())
}
fn money(a: &mut f64, b: f64) -> Result<()> {
    if !b.is_finite() || b < 0.0 {
        return Err(Error::new("InvalidCost"));
    }
    *a += b;
    if !a.is_finite() {
        return Err(Error::new("NumericOverflow"));
    }
    Ok(())
}
#[derive(Clone, Debug, Default, Serialize)]
pub struct Metrics {
    pub attempts: u64,
    /// The subset of exchanges that refreshed a cache, not inference answers.
    pub warm_requests: u64,
    pub failed_attempts: u64,
    pub partial_failed_attempts: u64,
    pub unaccounted_failed_attempts: u64,
    pub reported_cost_attempts: u64,
    pub estimated_cost_attempts: u64,
    pub unknown_cost_attempts: u64,
    pub reported_usd: f64,
    pub estimated_usd: f64,
    pub known_usd_subtotal: f64,
    pub known_usage_attempts: u64,
    pub unknown_usage_attempts: u64,
    pub prompt_tokens_known_subtotal: u64,
    pub completion_tokens_known_subtotal: u64,
    pub cached_tokens_known_subtotal: u64,
    pub cached_tokens_known_attempts: u64,
    pub cache_write_tokens_known_subtotal: u64,
    pub cache_write_tokens_known_attempts: u64,
    pub reasoning_tokens_known_subtotal: u64,
    pub reasoning_tokens_known_attempts: u64,
    pub response_bytes: u64,
    pub attempt_seconds: f64,
    pub retry_wait_seconds: f64,
    pub scheduled_retries: u64,
    pub tool_calls: u64,
    pub tool_results: u64,
    pub tool_failures: u64,
    pub tool_output_bytes: u64,
    pub tool_seconds: f64,
    pub unknown_tool_duration_results: u64,
    pub agent_calls: u64,
    pub agent_waits: u64,
    pub child_sends: u64,
    pub edits: u64,
    pub compaction_prompts: u64,
}
impl Metrics {
    pub fn merge(&mut self, other: &Self) -> Result<()> {
        macro_rules! counts { ($($field:ident),* $(,)?) => { $(add(&mut self.$field, other.$field)?;)* }; }
        counts!(
            attempts,
            warm_requests,
            failed_attempts,
            partial_failed_attempts,
            unaccounted_failed_attempts,
            reported_cost_attempts,
            estimated_cost_attempts,
            unknown_cost_attempts,
            known_usage_attempts,
            unknown_usage_attempts,
            prompt_tokens_known_subtotal,
            completion_tokens_known_subtotal,
            cached_tokens_known_subtotal,
            cached_tokens_known_attempts,
            cache_write_tokens_known_subtotal,
            cache_write_tokens_known_attempts,
            reasoning_tokens_known_subtotal,
            reasoning_tokens_known_attempts,
            response_bytes,
            scheduled_retries,
            tool_calls,
            tool_results,
            tool_failures,
            tool_output_bytes,
            unknown_tool_duration_results,
            agent_calls,
            agent_waits,
            child_sends,
            edits,
            compaction_prompts
        );
        macro_rules! amounts { ($($field:ident),*) => { $(money(&mut self.$field, other.$field)?;)* }; }
        amounts!(
            reported_usd,
            estimated_usd,
            known_usd_subtotal,
            attempt_seconds,
            retry_wait_seconds,
            tool_seconds
        );
        Ok(())
    }
    fn attempt(a: &Attempt) -> Result<Self> {
        if !a.valid() {
            return Err(Error::new("InvalidAttempt"));
        }
        Self::exchange(a)
    }
    fn warm(warm: &Warm) -> Result<Self> {
        if !warm.valid() {
            return Err(Error::new("InvalidWarm"));
        }
        let mut exchange = warm.exchange.clone();
        // Match the session fold: a reported zero against real tokens is not
        // a price. A recorded estimate takes its place, never a guessed zero.
        if let Some(usage) = &mut exchange.usage
            && !usage.reports_cost()
        {
            usage.cost_usd = None;
        }
        let mut metrics = Self::exchange(&exchange)?;
        metrics.warm_requests = 1;
        Ok(metrics)
    }
    fn exchange(a: &Attempt) -> Result<Self> {
        let mut m = Self {
            attempts: 1,
            response_bytes: a.bytes as u64,
            attempt_seconds: a.ms as f64 / 1000.0,
            ..Self::default()
        };
        if let Some(ms) = a.retry_ms {
            m.scheduled_retries = 1;
            m.retry_wait_seconds = ms as f64 / 1000.0;
        }
        let reported = a.usage.and_then(|u| u.cost_usd);
        // Validate even an unused estimate; never accept negative/NaN facts.
        for cost in [reported, a.cost_usd_estimate].into_iter().flatten() {
            if !cost.is_finite() || cost < 0.0 {
                return Err(Error::new("InvalidCost"));
            }
        }
        if let Some(cost) = reported {
            m.reported_cost_attempts = 1;
            m.reported_usd = cost;
            m.known_usd_subtotal = cost;
        } else if let Some(cost) = a.cost_usd_estimate {
            m.estimated_cost_attempts = 1;
            m.estimated_usd = cost;
            m.known_usd_subtotal = cost;
        } else {
            m.unknown_cost_attempts = 1;
        }
        if a.error.is_some() {
            m.failed_attempts = 1;
            m.partial_failed_attempts = u64::from(a.output_ms.is_some());
            m.unaccounted_failed_attempts = m.unknown_cost_attempts;
        }
        if let Some(u) = a.usage {
            if u.cached_tokens
                .unwrap_or(0)
                .checked_add(u.cache_write_tokens.unwrap_or(0))
                .is_none_or(|n| n > u.prompt_tokens)
                || u.reasoning_tokens.is_some_and(|n| n > u.completion_tokens)
                || u.cache_write_1h_tokens
                    .is_some_and(|n| u.cache_write_tokens.is_none_or(|w| n > w))
            {
                return Err(Error::new("InvalidUsage"));
            }
            m.known_usage_attempts = 1;
            m.prompt_tokens_known_subtotal = u.prompt_tokens;
            m.completion_tokens_known_subtotal = u.completion_tokens;
            if let Some(n) = u.cached_tokens {
                m.cached_tokens_known_attempts = 1;
                m.cached_tokens_known_subtotal = n;
            }
            if let Some(n) = u.cache_write_tokens {
                m.cache_write_tokens_known_attempts = 1;
                m.cache_write_tokens_known_subtotal = n;
            }
            if let Some(n) = u.reasoning_tokens {
                m.reasoning_tokens_known_attempts = 1;
                m.reasoning_tokens_known_subtotal = n;
            }
        } else {
            m.unknown_usage_attempts = 1;
        }
        Ok(m)
    }
}
#[derive(Clone, Debug, Serialize)]
pub struct Evidence {
    pub log: usize,
    pub first_line: usize,
    pub last_line: usize,
    pub tool: Option<usize>,
}
#[derive(Debug, Serialize)]
pub struct Candidate {
    pub kind: &'static str,
    pub group: usize,
    pub evidence: Vec<Evidence>,
}
#[derive(Debug, Serialize)]
pub struct Frame {
    pub id: usize,
    pub group: usize,
    pub model_group: usize,
    pub effort: Option<lh_core::wire::Effort>,
    pub evidence: Evidence,
    pub metrics: Metrics,
}
#[derive(Debug, Serialize)]
pub struct Turn {
    /// Started ordinal, including previous unterminated turns.
    pub id: usize,
    pub evidence: Evidence,
    pub outcome: Option<&'static str>,
    pub unterminated: bool,
    pub recorded_seconds: Option<f64>,
    pub trace: Option<TraceSummary>,
    pub metrics: Metrics,
    #[serde(skip)]
    started_ms: u64,
    #[serde(skip)]
    done_at_ms: Option<u64>,
}
#[derive(Debug, Serialize)]
pub struct Request {
    pub id: usize,
    pub turn: usize,
    pub frame: usize,
    pub purpose: &'static str,
    pub grouping: &'static str,
    pub evidence: Evidence,
    pub scheduled_retry_without_observed_followup: bool,
    pub metrics: Metrics,
    #[serde(skip)]
    last_attempt: u32,
}
#[derive(Debug, Serialize)]
pub struct AttemptRow {
    pub evidence: Evidence,
    pub turn: usize,
    pub frame: usize,
    pub request: usize,
    pub index: u32,
    pub http_status: u16,
    pub failed: bool,
    pub partial_output: bool,
    pub request_body_group: usize,
    pub metrics: Metrics,
}
/// Refreshes have their own evidence, never an inferred answer request or
/// a fabricated turn. Their metering is included once in aggregate metrics.
#[derive(Debug, Serialize)]
pub struct WarmRow {
    pub evidence: Evidence,
    pub at_ms: u64,
    pub phase: lh_core::warming::Phase,
    pub source: u64,
    pub request_body_group: usize,
    pub metrics: Metrics,
}
#[derive(Debug, Serialize)]
pub struct ToolRow {
    pub id: usize,
    pub turn: Option<usize>,
    pub frame: usize,
    pub kind: &'static str,
    pub policy_end_bytes: Option<u64>,
    pub action: Option<&'static str>,
    pub evidence: Evidence,
    pub status: Option<Status>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub output_bytes: Option<u64>,
    pub seconds: Option<f64>,
    #[serde(skip)]
    call_key: String,
    #[serde(skip)]
    command_key: Option<String>,
}
#[derive(Debug, Serialize)]
pub struct OriginSummary {
    pub parent_turn: u64,
    pub parent_bytes: u64,
    pub matched_parent_log: Option<usize>,
    pub matched_parent_tool: Option<usize>,
}
#[derive(Debug, Serialize)]
pub struct TraceSummary {
    pub evidence: Evidence,
    pub build_version: Option<String>,
    pub build_revision: Option<String>,
    pub build_dirty: Option<bool>,
    pub recorded_rates: Option<Cost>,
    pub retry_max: u32,
    pub idle_timeout_seconds: u32,
    pub command_timeout_seconds: u32,
    pub command_output_bytes: u32,
    pub max_running_agents: u32,
    pub compact_threshold: Option<u32>,
    pub origin: Option<OriginSummary>,
    #[serde(skip)]
    origin_key: Option<String>,
}
fn trace(t: lh_core::trace::Trace, evidence: Evidence) -> Result<TraceSummary> {
    if !t.valid() {
        return Err(Error::new("InvalidTrace"));
    }
    // Free-form version strings are not safe to export. Only numeric x.y.z.
    let version = &t.build.version;
    let safe = version.len() <= 64
        && version.split('.').count() == 3
        && version
            .split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    Ok(TraceSummary {
        evidence,
        build_version: safe.then_some(t.build.version),
        build_revision: t.build.revision,
        build_dirty: t.build.dirty,
        recorded_rates: t.cost,
        retry_max: t.retry_max.0,
        idle_timeout_seconds: t.idle_timeout_s.0,
        command_timeout_seconds: t.command_timeout_s.0,
        command_output_bytes: t.command_output_bytes.0,
        max_running_agents: t.max_running_agents.0,
        compact_threshold: t.compact_threshold.map(|n| n.0),
        origin: t.origin.as_ref().map(|o| OriginSummary {
            parent_turn: o.turn,
            parent_bytes: o.parent_bytes,
            matched_parent_log: None,
            matched_parent_tool: None,
        }),
        origin_key: t.origin.map(|o| o.tool_call_id),
    })
}
#[derive(Debug, Serialize)]
pub struct LogReport {
    pub id: usize,
    pub version: u64,
    pub cutoff_bytes: usize,
    pub cutoff_lines: usize,
    pub explicit_boundary: bool,
    pub complete_lines_excluded: usize,
    pub partial_tail_bytes_observed: usize,
    pub metrics: Metrics,
    pub observed_elapsed_seconds: Option<f64>,
    pub elapsed_incomplete: bool,
    pub unterminated_turns: usize,
    pub pending_tools: usize,
    pub compaction_without_edit: bool,
    pub missing_recorded_children: Vec<Evidence>,
    #[serde(skip)]
    recorded_children: BTreeMap<String, usize>,
    pub frames: Vec<Frame>,
    pub turns: Vec<Turn>,
    pub requests: Vec<Request>,
    pub attempts: Vec<AttemptRow>,
    pub warming: Vec<WarmRow>,
    pub tools: Vec<ToolRow>,
}
impl LogReport {
    pub fn rows(&self) -> usize {
        self.frames.len()
            + self.turns.len()
            + self.requests.len()
            + self.attempts.len()
            + self.warming.len()
            + self.tools.len()
            + self.missing_recorded_children.len()
    }
}
fn evidence(log: usize, line: usize, tool: Option<usize>) -> Evidence {
    Evidence {
        log,
        first_line: line,
        last_line: line,
        tool,
    }
}
fn intern(map: &mut BTreeMap<String, usize>, key: String) -> usize {
    let next = map.len();
    *map.entry(key).or_insert(next)
}
struct Scan {
    log: LogReport,
    turn: Option<usize>,
    frame: Option<usize>,
    request: Option<usize>,
    compact: bool,
    calls: BTreeMap<String, usize>,
    frames: BTreeMap<String, usize>,
    models: BTreeMap<String, usize>,
    bodies: BTreeMap<String, usize>,
}
impl Scan {
    fn fold(&mut self, m: &Metrics, request: bool) -> Result<()> {
        self.log.metrics.merge(m)?;
        if let Some(turn) = self.turn {
            self.log.turns[turn].metrics.merge(m)?;
        }
        if let Some(frame) = self.frame {
            self.log.frames[frame].metrics.merge(m)?;
        }
        if request && let Some(request) = self.request {
            self.log.requests[request].metrics.merge(m)?;
        }
        Ok(())
    }
    fn message(&mut self, m: Message, line: usize) -> Result<()> {
        let role = m.role;
        if m.prompt == Some(Prompt::Compact) {
            self.compact = true;
            self.fold(
                &Metrics {
                    compaction_prompts: 1,
                    ..Metrics::default()
                },
                false,
            )?;
        }
        if m.tool_calls.len() > lh_core::conversation::CALL_LIMIT {
            return Err(Error::new("ToolLimit"));
        }
        for call in m.tool_calls {
            call.validate().map_err(|_| Error::new("InvalidToolCall"))?;
            if role != Role::Assistant || self.calls.contains_key(&call.id) {
                return Err(Error::new("InvalidToolCall"));
            }
            let kind = match call.function.name.as_str() {
                "shell" => "shell",
                "agent" => "agent",
                "mcp" => "mcp",
                _ => "other",
            };
            let args = lh_core::json::value(call.function.arguments.as_bytes())
                .map_err(|_| Error::new("InvalidToolArguments"))?;
            if !args.is_object() {
                return Err(Error::new("InvalidToolArguments"));
            }
            let action = (kind == "agent").then(|| {
                if args.get("wait").is_some_and(|v| !v.is_null()) {
                    "wait"
                } else if args.get("stop") == Some(&Value::Bool(true)) {
                    "stop"
                } else {
                    "send"
                }
            });
            // Hash only internally; reports expose a batch-local group number.
            // Include input so reads of different artifacts are not conflated.
            let command_key = if kind == "shell" {
                args.get("command").and_then(Value::as_str).map(|command| {
                    hash(
                        serde_json::to_string(&(command, args.get("input")))
                            .unwrap_or_default()
                            .as_bytes(),
                    )
                })
            } else {
                None
            };
            let id = self.log.tools.len();
            self.calls.insert(call.id.clone(), id);
            self.log.tools.push(ToolRow {
                id,
                turn: self.turn.map(|i| i + 1),
                frame: self.frame.ok_or(Error::new("MissingFrame"))?,
                kind,
                policy_end_bytes: None,
                action,
                evidence: evidence(self.log.id, line, Some(id)),
                status: None,
                exit_code: None,
                signal: None,
                output_bytes: None,
                seconds: None,
                call_key: call.id,
                command_key,
            });
            self.fold(
                &Metrics {
                    tool_calls: 1,
                    agent_calls: u64::from(kind == "agent"),
                    agent_waits: u64::from(action == Some("wait")),
                    ..Metrics::default()
                },
                false,
            )?;
        }
        if role == Role::Tool {
            let key = m.tool_call_id.ok_or(Error::new("MissingToolCallId"))?;
            let id = *self.calls.get(&key).ok_or(Error::new("UnknownToolCall"))?;
            let result = m.result.ok_or(Error::new("MissingToolResult"))?;
            let tool = &mut self.log.tools[id];
            if tool.status.is_some() {
                return Err(Error::new("DuplicateToolResult"));
            }
            tool.evidence.last_line = line;
            tool.status = Some(result.status);
            tool.exit_code = result.exit_code;
            tool.signal = result.signal;
            tool.output_bytes = Some(result.output_bytes as u64);
            tool.seconds = result.elapsed_ms.map(|n| n as f64 / 1000.0);
            let owner_turn = tool.turn;
            let owner_frame = tool.frame;
            let metric = Metrics {
                tool_results: 1,
                tool_failures: u64::from(
                    result.status != Status::Exited || result.exit_code.is_some_and(|n| n != 0),
                ),
                tool_output_bytes: result.output_bytes as u64,
                tool_seconds: result.elapsed_ms.unwrap_or(0) as f64 / 1000.0,
                unknown_tool_duration_results: u64::from(result.elapsed_ms.is_none()),
                ..Metrics::default()
            };
            self.log.metrics.merge(&metric)?;
            self.log.frames[owner_frame].metrics.merge(&metric)?;
            if let Some(turn) = owner_turn {
                self.log.turns[turn - 1].metrics.merge(&metric)?;
            }
        } else if m.result.is_some() || m.tool_call_id.is_some() {
            return Err(Error::new("InvalidMessage"));
        }
        Ok(())
    }
    fn record(&mut self, value: Value, line: usize, end_bytes: u64) -> Result<()> {
        let record: Record =
            serde_json::from_value(value).map_err(|_| Error::new("InvalidRecord"))?;
        if self.frame.is_none() && !matches!(record, Record::Frame(_)) {
            return Err(Error::new("MissingFrame"));
        }
        match record {
            Record::Frame(frame) => {
                let model_group = intern(&mut self.models, frame.model.clone());
                let group = intern(
                    &mut self.frames,
                    hash(&serde_json::to_vec(&frame).map_err(|_| Error::new("InvalidFrame"))?),
                );
                if let Some(previous) = self.frame {
                    self.log.frames[previous].evidence.last_line = line - 1;
                }
                let id = self.log.frames.len();
                self.log.frames.push(Frame {
                    id,
                    group,
                    model_group,
                    effort: frame.effort,
                    evidence: evidence(self.log.id, line, None),
                    metrics: Metrics::default(),
                });
                self.frame = Some(id);
            }
            Record::Started { at_ms } => {
                if let Some(turn) = self.turn {
                    self.log.turns[turn].evidence.last_line = line - 1;
                }
                let index = self.log.turns.len();
                self.log.turns.push(Turn {
                    id: index + 1,
                    evidence: evidence(self.log.id, line, None),
                    outcome: None,
                    unterminated: true,
                    recorded_seconds: None,
                    trace: None,
                    metrics: Metrics::default(),
                    started_ms: at_ms,
                    done_at_ms: None,
                });
                self.turn = Some(index);
                self.request = None;
                self.compact = false;
            }
            Record::Done {
                outcome,
                error,
                ms,
                at_ms,
                ..
            } => {
                let turn = self.turn.take().ok_or(Error::new("DoneOutsideTurn"))?;
                if outcome.is_some() == error.is_some() {
                    return Err(Error::new("InvalidOutcome"));
                }
                let t = &mut self.log.turns[turn];
                t.evidence.last_line = line;
                t.unterminated = false;
                t.recorded_seconds = Some(ms as f64 / 1000.0);
                t.done_at_ms = at_ms;
                t.outcome = Some(match outcome {
                    Some(lh_core::record::Outcome::Completed) => "completed",
                    Some(lh_core::record::Outcome::ApprovalRequired) => "approval_required",
                    None => "error",
                });
                self.request = None;
            }
            Record::Attempt(a) => {
                let turn = self.turn.ok_or(Error::new("AttemptOutsideTurn"))?;
                let frame = self.frame.ok_or(Error::new("MissingFrame"))?;
                let m = Metrics::attempt(&a)?;
                let new = a.attempt == 1 || self.request.is_none();
                if new {
                    let id = self.log.requests.len();
                    self.log.requests.push(Request {
                        id,
                        turn: turn + 1,
                        frame,
                        purpose: if self.compact {
                            "compaction_inferred"
                        } else {
                            "answer_inferred"
                        },
                        grouping: if a.attempt == 1 {
                            "attempt_reset"
                        } else {
                            "ambiguous"
                        },
                        evidence: evidence(self.log.id, line, None),
                        scheduled_retry_without_observed_followup: false,
                        metrics: Metrics::default(),
                        last_attempt: 0,
                    });
                    self.request = Some(id);
                }
                let request = self.request.ok_or(Error::new("MissingRequest"))?;
                let r = &mut self.log.requests[request];
                if !new
                    && (r.last_attempt.checked_add(1) != Some(a.attempt)
                        || !r.scheduled_retry_without_observed_followup)
                {
                    r.grouping = "ambiguous";
                }
                r.evidence.last_line = line;
                r.last_attempt = a.attempt;
                r.scheduled_retry_without_observed_followup = a.retry_ms.is_some();
                let body = intern(&mut self.bodies, a.body_sha256);
                self.log.attempts.push(AttemptRow {
                    evidence: evidence(self.log.id, line, None),
                    turn: turn + 1,
                    frame,
                    request,
                    index: a.attempt,
                    http_status: a.http_status,
                    failed: a.error.is_some(),
                    partial_output: a.output_ms.is_some(),
                    request_body_group: body,
                    metrics: m.clone(),
                });
                self.fold(&m, true)?;
            }
            Record::Warm(warm) => {
                let metrics = Metrics::warm(&warm)?;
                let request_body_group = intern(&mut self.bodies, warm.exchange.body_sha256);
                self.log.warming.push(WarmRow {
                    evidence: evidence(self.log.id, line, None),
                    at_ms: warm.at_ms,
                    phase: warm.phase,
                    source: warm.source,
                    request_body_group,
                    metrics: metrics.clone(),
                });
                // Do not disturb the current inference request's grouping.
                self.fold(&metrics, false)?;
            }
            Record::Message { message } => self.message(message, line)?,
            Record::Edit { .. } => {
                self.calls.clear();
                self.compact = false;
                self.request = None;
                self.fold(
                    &Metrics {
                        edits: 1,
                        ..Metrics::default()
                    },
                    false,
                )?;
            }
            Record::Child { name, .. } => {
                self.log.recorded_children.entry(name).or_insert(line);
                self.fold(
                    &Metrics {
                        child_sends: 1,
                        ..Metrics::default()
                    },
                    false,
                )?;
            }
            Record::Settings(_) => {}
            Record::Policy(policy) => {
                let call = self
                    .calls
                    .get(&policy.tool_call_id)
                    .ok_or(Error::new("UnknownPolicyCall"))?;
                self.log.tools[*call].policy_end_bytes = Some(end_bytes);
            }
            Record::Trace(t) => {
                let turn = self.turn.ok_or(Error::new("TraceOutsideTurn"))?;
                if self.log.turns[turn].trace.is_some() {
                    return Err(Error::new("DuplicateTrace"));
                }
                self.log.turns[turn].trace = Some(trace(t, evidence(self.log.id, line, None))?);
            }
        }
        Ok(())
    }
}
pub fn scan(bytes: &[u8], frozen: &Frozen) -> Result<LogReport> {
    let mut scan = Scan {
        log: LogReport {
            id: frozen.id,
            version: frozen.version,
            cutoff_bytes: frozen.cutoff_bytes,
            cutoff_lines: frozen.cutoff_lines,
            explicit_boundary: frozen.explicit_boundary,
            complete_lines_excluded: frozen.observed_complete_lines - frozen.cutoff_lines,
            partial_tail_bytes_observed: frozen.partial_tail_bytes,
            metrics: Metrics::default(),
            observed_elapsed_seconds: None,
            elapsed_incomplete: false,
            unterminated_turns: 0,
            pending_tools: 0,
            compaction_without_edit: false,
            missing_recorded_children: Vec::new(),
            recorded_children: BTreeMap::new(),
            frames: Vec::new(),
            turns: Vec::new(),
            requests: Vec::new(),
            attempts: Vec::new(),
            warming: Vec::new(),
            tools: Vec::new(),
        },
        turn: None,
        frame: None,
        request: None,
        compact: false,
        calls: BTreeMap::new(),
        frames: BTreeMap::new(),
        models: BTreeMap::new(),
        bodies: BTreeMap::new(),
    };
    let mut reader = std::io::Cursor::new(bytes);
    let mut count = 0;
    loop {
        let record = lh_host::file::line(&mut reader, RECORD_BYTES + 1)
            .map_err(|_| Error::new("FileRead"))?;
        if record.is_empty() {
            break;
        }
        count += 1;
        let parse = || -> Result<Value> {
            if record.len() > RECORD_BYTES {
                return Err(Error::new("RecordLimit"));
            }
            if count > RECORDS {
                return Err(Error::new("RecordCountLimit"));
            }
            if record.last() != Some(&b'\n') {
                return Err(Error::new("IncompletePrefix"));
            }
            lh_core::json::value(&record).map_err(|_| Error::new("InvalidJson"))
        };
        let value = parse().map_err(|e| e.at(frozen.id, count))?;
        if count == 1 {
            if header(&record).map_err(|e| e.at(frozen.id, count))? != frozen.version {
                return Err(Error::new("VersionMismatch").at(frozen.id, count));
            }
        } else {
            scan.record(value, count, reader.position())
                .map_err(|e| e.at(frozen.id, count))?;
        }
        if scan.log.rows() > ROWS {
            return Err(Error::new("ReportRowLimit"));
        }
    }
    if count != frozen.cutoff_lines {
        return Err(Error::new("LineCountMismatch"));
    }
    if let Some(turn) = scan.turn {
        scan.log.turns[turn].evidence.last_line = count;
    }
    if let Some(frame) = scan.frame {
        scan.log.frames[frame].evidence.last_line = count;
    }
    scan.log.unterminated_turns = scan.log.turns.iter().filter(|t| t.unterminated).count();
    scan.log.pending_tools = scan.log.tools.iter().filter(|t| t.status.is_none()).count();
    scan.log.compaction_without_edit = scan.compact;
    // Historical Done.ms includes setup before Started. Only an explicit
    // completion wall timestamp shares Started's clock origin.
    scan.log.elapsed_incomplete = scan
        .log
        .turns
        .iter()
        .any(|turn| turn.done_at_ms.is_none_or(|end| end < turn.started_ms));
    if !scan.log.elapsed_incomplete {
        let start = scan.log.turns.iter().map(|t| t.started_ms).min();
        let end = scan.log.turns.iter().filter_map(|t| t.done_at_ms).max();
        scan.log.observed_elapsed_seconds = start
            .zip(end)
            .and_then(|(start, end)| end.checked_sub(start))
            .map(|ms| ms as f64 / 1000.0);
    }
    Ok(scan.log)
}
#[derive(Debug, Serialize)]
pub struct RootReport {
    pub id: usize,
    pub log: usize,
    pub logs: Vec<usize>,
    pub metrics: Metrics,
    pub descendants_without_explicit_boundaries: Vec<usize>,
}
#[derive(Debug, Serialize)]
pub struct EdgeSummary {
    pub root: usize,
    pub parent: usize,
    pub child: usize,
}
#[derive(Debug, Serialize)]
pub struct Report {
    #[serde(skip)]
    pub(super) source_directories: Vec<crate::fs::Dir>,
    pub schema: u32,
    pub recipe_sha256: String,
    pub non_atomic_collection: bool,
    pub incomplete_discovery: Vec<snapshot::Discovery>,
    pub totals_unique_logs: Metrics,
    pub roots_overlap: bool,
    pub roots: Vec<RootReport>,
    pub edges: Vec<EdgeSummary>,
    pub logs: Vec<LogReport>,
    pub candidates: Vec<Candidate>,
    pub limitations: Vec<&'static str>,
}
fn seconds(value: Option<f64>) -> String {
    value
        .map(|value| format!("{value:.3}s"))
        .unwrap_or_else(|| "unknown".into())
}
impl Report {
    pub fn new(manifest: &Manifest, mut logs: Vec<LogReport>) -> Result<Self> {
        // Index parent sends once. Unresolved child origins must not scan
        // every parent tool: accepted batches can contain tens of thousands.
        let mut sends: BTreeMap<(usize, u64, u64), BTreeMap<String, Option<usize>>> =
            BTreeMap::new();
        for (parent, log) in logs.iter().enumerate() {
            for tool in &log.tools {
                if tool.kind == "agent"
                    && tool.action == Some("send")
                    && let (Some(turn), Some(bytes)) = (tool.turn, tool.policy_end_bytes)
                {
                    sends
                        .entry((parent, turn as u64, bytes))
                        .or_default()
                        .entry(tool.call_key.clone())
                        .and_modify(|id| *id = None)
                        .or_insert(Some(tool.id));
                }
            }
        }
        let mut parents = vec![BTreeSet::new(); logs.len()];
        for edge in &manifest.edges {
            parents[edge.child].insert(edge.parent);
        }
        for child in 0..logs.len() {
            for turn in 0..logs[child].turns.len() {
                let Some(trace) = logs[child].turns[turn].trace.as_ref() else {
                    continue;
                };
                let Some(origin) = trace.origin.as_ref() else {
                    continue;
                };
                let key = trace.origin_key.as_deref().unwrap_or_default();
                let (mut matched, mut ambiguous) = (None, false);
                for parent in &parents[child] {
                    if let Some(id) = sends
                        .get(&(*parent, origin.parent_turn, origin.parent_bytes))
                        .and_then(|calls| calls.get(key))
                    {
                        match id {
                            Some(id) if matched.is_none() => matched = Some((*parent, *id)),
                            _ => ambiguous = true,
                        }
                    }
                }
                if !ambiguous && let Some((parent, tool)) = matched {
                    let origin = logs[child].turns[turn]
                        .trace
                        .as_mut()
                        .and_then(|t| t.origin.as_mut())
                        .ok_or(Error::new("OriginInvariant"))?;
                    origin.matched_parent_log = Some(parent);
                    origin.matched_parent_tool = Some(tool);
                }
            }
        }
        let mut incomplete_discovery = manifest.incomplete_discovery.clone();
        for (parent, log) in logs.iter_mut().enumerate() {
            let discovered: BTreeSet<String> = manifest
                .edges
                .iter()
                .filter(|edge| edge.parent == parent)
                .map(|edge| edge.name.clone())
                .collect();
            log.missing_recorded_children = log
                .recorded_children
                .iter()
                .filter(|(name, _)| !discovered.contains(*name))
                .map(|(_, line)| evidence(parent, *line, None))
                .collect();
            if !log.missing_recorded_children.is_empty() {
                for root in &manifest.selections {
                    if root.logs.contains(&parent) {
                        incomplete_discovery.push(snapshot::Discovery {
                            root: root.id,
                            parent,
                            code: "recorded_children_missing".into(),
                        });
                    }
                }
            }
        }
        if logs.iter().map(LogReport::rows).sum::<usize>() > ROWS {
            return Err(Error::new("ReportRowLimit"));
        }
        let mut total = Metrics::default();
        let mut roots = Vec::new();
        let mut counted = BTreeSet::new();
        let mut overlap = false;
        for log in &logs {
            total.merge(&log.metrics)?;
        }
        for selection in &manifest.selections {
            let mut metrics = Metrics::default();
            for id in &selection.logs {
                metrics.merge(&logs[*id].metrics)?;
                if !counted.insert(*id) {
                    overlap = true;
                }
            }
            roots.push(RootReport {
                id: selection.id,
                log: selection.log,
                logs: selection.logs.clone(),
                metrics,
                descendants_without_explicit_boundaries: selection
                    .logs
                    .iter()
                    .copied()
                    .filter(|id| *id != selection.log && !manifest.logs[*id].explicit_boundary)
                    .collect(),
            });
        }
        let mut repeated: BTreeMap<String, Vec<Evidence>> = BTreeMap::new();
        let mut candidates = Vec::new();
        for log in &logs {
            for tool in &log.tools {
                if let Some(key) = &tool.command_key {
                    repeated
                        .entry(key.clone())
                        .or_default()
                        .push(tool.evidence.clone());
                }
                if tool
                    .output_bytes
                    .is_some_and(|n| n >= manifest.options.large_output_bytes)
                {
                    candidates.push(Candidate {
                        kind: "large_output",
                        group: candidates.len(),
                        evidence: vec![tool.evidence.clone()],
                    });
                }
            }
        }
        // Sort groups by evidence, not by a secret-derived digest.
        let mut groups: Vec<_> = repeated
            .into_values()
            .filter(|e| e.len() >= manifest.options.repeat_count)
            .collect();
        groups.sort_by_key(|e| (e[0].log, e[0].first_line));
        for evidence in groups {
            candidates.push(Candidate {
                kind: "repeated_command",
                group: candidates.len(),
                evidence,
            });
        }
        Ok(Self {
            source_directories: Vec::new(),
            schema: 1,
            recipe_sha256: manifest.recipe_sha256.clone(),
            non_atomic_collection: true,
            incomplete_discovery,
            totals_unique_logs: total,
            roots_overlap: overlap,
            roots,
            edges: manifest
                .edges
                .iter()
                .map(|edge| EdgeSummary {
                    root: edge.root,
                    parent: edge.parent,
                    child: edge.child,
                })
                .collect(),
            logs,
            candidates,
            limitations: vec![
                "Discovery and cutoffs are non-atomic; later appends are excluded and not inspected.",
                "Unterminated means missing Done in the prefix, not running or crashed.",
                "Known cost/token subtotals exclude unknown attempts and unavailable children; failures without output are not assumed free.",
                "Root totals overlap when selected trees overlap; only totals_unique_logs is additive.",
                "Inference request groups use attempt resets; purpose uses compact prompt through Edit and is inferred. Cache refreshes have separate explicit rows and are included once in total exchange metrics.",
                "Historical child attribution needs explicit per-log cutoffs; no temporal ownership is invented.",
                "Tool/attempt seconds are summed work, not elapsed time. Elapsed spans require explicit completion wall timestamps; historical Done.ms includes preflight and cannot be added to Started.at_ms.",
                "Repeated commands and large outputs are candidates, not verdicts; edits/external changes can justify them.",
                "No artifact reads, task-quality scoring, setup/review classification, or automatic drilldown.",
                "Typed record parsing is not runtime replay validation; no inference or provider calls occur.",
                "Reports retain numeric structure and build provenance; private manifests contain source paths. Hashes are not anonymization.",
            ],
        })
    }
    pub fn text(&self) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        let m = &self.totals_unique_logs;
        let _ = writeln!(
            out,
            "Session audit (non-atomic frozen prefixes)\nRecipe: {}",
            self.recipe_sha256
        );
        let _ = writeln!(
            out,
            "{} unique logs; {} selected roots; overlapping roots: {}",
            self.logs.len(),
            self.roots.len(),
            self.roots_overlap
        );
        let _ = writeln!(
            out,
            "{} attempts ({} cache refreshes): {} reported, {} estimated, {} unknown cost",
            m.attempts,
            m.warm_requests,
            m.reported_cost_attempts,
            m.estimated_cost_attempts,
            m.unknown_cost_attempts
        );
        let _ = writeln!(
            out,
            "${:.6} known subtotal (${:.6} reported + ${:.6} estimated); NOT a complete bill",
            m.known_usd_subtotal, m.reported_usd, m.estimated_usd
        );
        let _ = writeln!(
            out,
            "{} failed attempts, {} unaccounted; {} known usage, {} unknown usage",
            m.failed_attempts,
            m.unaccounted_failed_attempts,
            m.known_usage_attempts,
            m.unknown_usage_attempts
        );
        let _ = writeln!(
            out,
            "{} prompt + {} completion tokens (known subtotals); {} tool calls; {} waits",
            m.prompt_tokens_known_subtotal,
            m.completion_tokens_known_subtotal,
            m.tool_calls,
            m.agent_waits
        );
        let _ = writeln!(
            out,
            "{:.3}s attempt work; {:.3}s tool work; {:.3}s scheduled retry waits (not elapsed)",
            m.attempt_seconds, m.tool_seconds, m.retry_wait_seconds
        );
        for root in &self.roots {
            let _ = writeln!(
                out,
                "root {}: log {}, {} logs, ${:.6} known, {} unknown-cost attempts; {} descendants without explicit cutoffs",
                root.id,
                root.log,
                root.logs.len(),
                root.metrics.known_usd_subtotal,
                root.metrics.unknown_cost_attempts,
                root.descendants_without_explicit_boundaries.len()
            );
        }
        for log in &self.logs {
            let _ = writeln!(
                out,
                "log {} v{}: lines 1-{}, {} bytes, ${:.6} known; {} unknown cost, {} unterminated turns, {} pending tools, {} torn-tail bytes, {} excluded complete lines; elapsed {}{}",
                log.id,
                log.version,
                log.cutoff_lines,
                log.cutoff_bytes,
                log.metrics.known_usd_subtotal,
                log.metrics.unknown_cost_attempts,
                log.unterminated_turns,
                log.pending_tools,
                log.partial_tail_bytes_observed,
                log.complete_lines_excluded,
                seconds(log.observed_elapsed_seconds),
                if log.elapsed_incomplete {
                    " (incomplete)"
                } else {
                    ""
                }
            );
            for turn in &log.turns {
                let _ = writeln!(
                    out,
                    "  turn {} lines {}-{}: {}, ${:.6} known, {} unknown cost; {} recorded",
                    turn.id,
                    turn.evidence.first_line,
                    turn.evidence.last_line,
                    turn.outcome.unwrap_or("unterminated"),
                    turn.metrics.known_usd_subtotal,
                    turn.metrics.unknown_cost_attempts,
                    seconds(turn.recorded_seconds)
                );
            }
            for request in &log.requests {
                let _ = writeln!(
                    out,
                    "  request {} turn {} frame {} lines {}-{}: {}, {}, {} attempts, ${:.6} known",
                    request.id,
                    request.turn,
                    request.frame,
                    request.evidence.first_line,
                    request.evidence.last_line,
                    request.purpose,
                    request.grouping,
                    request.metrics.attempts,
                    request.metrics.known_usd_subtotal
                );
            }
        }
        for candidate in &self.candidates {
            let _ = write!(out, "candidate {} {}:", candidate.group, candidate.kind);
            for e in &candidate.evidence {
                let _ = write!(
                    out,
                    " log {} lines {}-{} tool {};",
                    e.log,
                    e.first_line,
                    e.last_line,
                    e.tool
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "none".into())
                );
            }
            out.push('\n');
        }
        let _ = writeln!(
            out,
            "{} incomplete-discovery observations",
            self.incomplete_discovery.len()
        );
        for limitation in &self.limitations {
            let _ = writeln!(out, "- {limitation}");
        }
        out
    }
}

#[cfg(test)]
mod warming_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn warm_metrics_keep_error_billing_separate_from_inference_attempt_validation() {
        let warm = Warm {
            at_ms: 1,
            phase: lh_core::warming::Phase::Idle,
            source: 10,
            exchange: Attempt {
                attempt: 1,
                error: Some("EmptyResponse".into()),
                usage: Some(
                    lh_core::usage::Usage::parse(&json!({
                        "prompt_tokens": 10, "completion_tokens": 1, "cost": 0.25
                    }))
                    .unwrap(),
                ),
                body_sha256: "0123456789abcdef".into(),
                ..Attempt::default()
            },
        };
        assert!(Metrics::attempt(&warm.exchange).is_err());
        let metrics = Metrics::warm(&warm).unwrap();
        assert_eq!(metrics.warm_requests, 1);
        assert_eq!(metrics.failed_attempts, 1);
        assert_eq!(metrics.known_usd_subtotal, 0.25);
        assert_eq!(metrics.prompt_tokens_known_subtotal, 10);
        let mut total = Metrics::default();
        total.merge(&metrics).unwrap();
        assert_eq!(total.attempts, 1);
        assert_eq!(total.warm_requests, 1);
        assert_eq!(total.known_usd_subtotal, 0.25);
        let mut estimated = warm;
        estimated.exchange.usage.as_mut().unwrap().cost_usd = Some(0.0);
        estimated.exchange.cost_usd_estimate = Some(0.125);
        let metrics = Metrics::warm(&estimated).unwrap();
        assert_eq!(metrics.reported_cost_attempts, 0);
        assert_eq!(metrics.estimated_cost_attempts, 1);
        assert_eq!(metrics.known_usd_subtotal, 0.125);
    }
}
