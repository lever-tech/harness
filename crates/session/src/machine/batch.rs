//! A reply's calls, as one batch. Every call is checked and decided before
//! any runs, and every decision is on disk before the first effect: a stop
//! anywhere in the batch stops it whole, and a crash can tell a call that
//! never started from one that may have run.
//!
//! Decisions stay facts. A later stop or failure does not rewrite an
//! `allow`; the call's result says truthfully that it did not run.
use super::{Effect, Live, Machine, Now, Ruling, Stage, ToolRequest};
use crate::record::{Outcome, Record};
use lh_core::{
    argv::Argv,
    conversation::{Call, Message, Skip, ToolResult},
    error::{Error, Result},
    policy::{self, Action, Approval, Rules, Verdict},
    record::{PolicyRecord, WHY_LIMIT},
    status::Phase,
    text,
};
use serde_json::Value;
use std::collections::BTreeMap;

pub(super) struct Batch {
    calls: Vec<Planned>,
    /// The call being decided, then the call being run.
    next: usize,
    /// Why nothing more of the batch runs.
    halt: Option<Error>,
}

struct Planned {
    id: String,
    /// What the call asks for, or why it cannot run, in words for the model.
    request: std::result::Result<ToolRequest, String>,
    decided: Decided,
}

#[derive(Default)]
struct Decided {
    decision: Option<Action>,
    /// The number from 1 of the rule that decided.
    rule: Option<u32>,
    why: Option<String>,
    approval: Option<Approval>,
    /// A program's reason for a deny, which the model reads.
    reason: Option<String>,
}

/// What the rules say about a call.
enum Rule {
    Decided(Decided),
    /// A program picks the action.
    Program {
        program: Argv,
        input: Value,
        decided: Decided,
    },
}

impl Batch {
    /// Agents own the phase only after every non-agent call has a result.
    fn phase(&self) -> Phase {
        let remaining = &self.calls[self.next..];
        let other = remaining.iter().any(|planned| {
            matches!(
                planned.request,
                Ok(ToolRequest::Shell(_) | ToolRequest::Mcp(_))
            )
        });

        match other {
            true => Phase::Tool,
            false => Phase::Agents,
        }
    }

    /// Correlates the next event with the one call this batch awaits.
    pub(super) fn current(&self) -> &str {
        &self.calls[self.next].id
    }

    /// Supplies the request and rule explanation while an approval is pending.
    pub(super) fn question(&self) -> Option<(&ToolRequest, &str)> {
        let planned = &self.calls[self.next];
        let request = planned.request.as_ref().ok()?;

        Some((request, planned.decided.why.as_deref().unwrap_or_default()))
    }
}

impl Machine {
    /// Freezes the whole reply's calls before deciding or running any of them.
    pub(super) fn batch(
        &mut self,
        calls: &[Call],
        replaced: &[(String, String)],
        now: Now,
    ) -> Result<()> {
        let mut children = BTreeMap::new();
        let planned = (calls.iter())
            .map(|call| {
                let repaired = replaced.iter().find(|(id, _)| *id == call.id);

                Planned {
                    id: call.id.clone(),
                    request: match repaired {
                        Some((_, why)) => Err(why.clone()),
                        None => self.prepare(call, &mut children),
                    },
                    decided: Decided::default(),
                }
            })
            .collect();

        let batch = Batch {
            calls: planned,
            next: 0,
            halt: None,
        };
        self.decide(batch, now)
    }

    /// Decides the calls from `next` on, in order, until one needs a program
    /// or the user. Once the batch halts, the rest stay undecided.
    fn decide(&mut self, mut batch: Batch, now: Now) -> Result<()> {
        while batch.next < batch.calls.len() {
            if self.stopping && batch.halt.is_none() {
                batch.halt = Some(Error::new(Error::CANCELLED));
            }

            let halted = batch.halt.is_some();
            let planned = &mut batch.calls[batch.next];

            let Ok(request) = &planned.request else {
                batch.next += 1;
                continue;
            };
            if halted {
                batch.next += 1;
                continue;
            }

            if planned.decided.decision.is_none() {
                match self.rule(request) {
                    Rule::Decided(decided) => planned.decided = decided,
                    Rule::Program {
                        program,
                        input,
                        decided,
                    } => {
                        planned.decided = decided;
                        self.effects.push(Effect::Consult {
                            call: planned.id.clone(),
                            program,
                            input,
                        });
                        self.stage = Stage::Consult(batch);
                        return Ok(());
                    }
                }
            }

            let asks = planned.decided.decision == Some(Action::Ask);
            let answer = planned.decided.approval;

            if asks && answer.is_none() && self.config.approver {
                let label = request.label();
                let asked = Live::Asked {
                    call: planned.id.clone(),
                    why: planned.decided.why.clone().unwrap_or_default(),
                };

                self.phase(now, Phase::Approval, Some(&label));
                self.effects.push(Effect::Live(asked));
                self.stage = Stage::Approval(batch);
                return Ok(());
            }

            if asks && answer.is_none() {
                batch.halt = Some(Error::new(Error::APPROVAL_REQUIRED));
            }
            if answer == Some(Approval::Cancelled) {
                batch.halt = Some(Error::new(Error::CANCELLED));
            }
            batch.next += 1;
        }

        self.record(batch, now)
    }

    pub(super) fn ruled(&mut self, call: &str, ruling: Result<Ruling>, now: Now) -> Result<()> {
        let mut batch = match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Consult(batch) if batch.current() == call => batch,
            other => {
                self.stage = other;
                return Ok(());
            }
        };
        let decided = &mut batch.calls[batch.next].decided;

        match ruling {
            Ok(Ruling { action, why }) => {
                decided.decision = Some(action);

                match (action, why) {
                    // What the program said goes with the rule.
                    (Action::Ask, Some(reason)) => {
                        let rule = decided.why.take().unwrap_or_default();
                        let why = format!("{rule}; {reason}");
                        decided.why = Some(text::prefix(&why, WHY_LIMIT).into());
                    }
                    (Action::Deny, reason) => decided.reason = reason,
                    _ => {}
                }
            }
            // No ruling, no call: the batch ends with the program's failure.
            Err(error) => {
                *decided = Decided::default();
                batch.halt.get_or_insert(error);
            }
        }

        self.decide(batch, now)
    }

    pub(super) fn answer(&mut self, call: &str, approval: Approval, now: Now) -> Result<()> {
        match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Approval(batch) if batch.current() == call => {
                self.answered(batch, approval, now)
            }
            other => {
                self.stage = other;
                Ok(())
            }
        }
    }

    pub(super) fn answered(
        &mut self,
        mut batch: Batch,
        approval: Approval,
        now: Now,
    ) -> Result<()> {
        batch.calls[batch.next].decided.approval = Some(approval);
        self.decide(batch, now)
    }

    /// Writes every decision, then starts the batch from its first call.
    fn record(&mut self, mut batch: Batch, now: Now) -> Result<()> {
        let mut any = false;

        for planned in &batch.calls {
            let Ok(request) = &planned.request else {
                continue;
            };
            self.append(Record::Policy(policy_record(request, &planned.decided)))?;
            any = true;
        }
        if any {
            self.effects.push(Effect::Sync);
        }

        batch.next = 0;
        self.run(batch, now)
    }

    /// Answers the calls from `next` on, in order, until one has to run.
    fn run(&mut self, mut batch: Batch, now: Now) -> Result<()> {
        while batch.next < batch.calls.len() {
            let halted = batch.halt.is_some() || self.stopping;
            let planned = &batch.calls[batch.next];
            let id = planned.id.clone();

            let request = match &planned.request {
                Ok(request) => request,
                Err(why) => {
                    self.message(invalid(id, why))?;
                    batch.next += 1;
                    continue;
                }
            };

            let skip = policy::skip_reason(planned.decided.decision, planned.decided.approval)?;
            let message = match skip {
                Some(Skip::ApprovalRequired) => skipped(id, Skip::ApprovalRequired, None),
                Some(skip) => skipped(id, skip, planned.decided.reason.clone()),
                None if halted => skipped(id, Skip::NotRun, None),
                None => {
                    let mut request = request.clone();

                    if let Err(why) = self.ready(&mut request)? {
                        self.message(invalid(id, &why))?;
                        batch.next += 1;
                        continue;
                    }

                    let label = request.label();
                    let phase = batch.phase();
                    let addressed = request
                        .addressed(&self.state)
                        .ok_or(Error::new("UnknownCall"))?;
                    let request = Box::new(addressed);

                    self.phase(now, phase, Some(&label));
                    self.effects.push(Effect::Run(request));
                    self.stage = Stage::Run(batch);
                    return Ok(());
                }
            };

            self.message(message)?;
            batch.next += 1;
        }

        if self.stopping {
            return self.finish(Outcome::Cancelled, None, now);
        }
        match batch.halt {
            None => self.step(now),
            Some(error) if error.name() == Error::APPROVAL_REQUIRED => {
                self.finish(Outcome::ApprovalRequired, None, now)
            }
            Some(error) if error.name() == Error::CANCELLED => {
                self.finish(Outcome::Cancelled, None, now)
            }
            Some(error) => self.finish(Outcome::Failed, Some(error), now),
        }
    }

    pub(super) fn ran(
        &mut self,
        call: &str,
        ran: std::result::Result<Box<Message>, String>,
        now: Now,
    ) -> Result<()> {
        let mut batch = match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Run(batch) if batch.current() == call => batch,
            other => {
                self.stage = other;
                return Ok(());
            }
        };

        let message = match ran {
            Ok(message) => {
                // The user stopped it, or the harness lost its output or its
                // processes: nothing after it runs.
                let stop = message.result.as_ref().and_then(ToolResult::stop);
                if let Some(stop) = stop {
                    batch.halt.get_or_insert(stop);
                }
                *message
            }
            Err(why) => invalid(call.to_owned(), &why),
        };

        self.message(message)?;
        batch.next += 1;
        self.run(batch, now)
    }

    /// Applies one tool's rules through the shared automatic and program paths.
    fn rule(&self, request: &ToolRequest) -> Rule {
        let allowed = Rule::Decided(Decided {
            decision: Some(Action::Allow),
            ..Decided::default()
        });

        // `auto` allows every call: the record says so by naming no rule.
        if self.config.auto {
            return allowed;
        }

        let Some((tool, text)) = request.policy_text() else {
            return allowed;
        };
        let rules = self
            .config
            .policy
            .rules(tool)
            .expect("a known tool has rules");
        let matched = rules.decide(&text);

        if request.discovery() && matched.is_none() {
            return allowed;
        }

        let why = policy::describe(tool, matched);

        let decided = Decided {
            rule: matched.map(|(number, _)| number as u32),
            why: Some(text::prefix(&why, WHY_LIMIT).into()),
            ..Decided::default()
        };

        match Rules::verdict(matched) {
            Verdict::Action(action) => Rule::Decided(Decided {
                decision: Some(*action),
                ..decided
            }),
            Verdict::Program(program) => {
                let shell = self.state.shell().expect("a session has a shell");
                let input = request.policy_input(tool, &text, &self.config.profile, shell);

                Rule::Program {
                    program: program.clone(),
                    input,
                    decided,
                }
            }
        }
    }
}

/// Preserves a decision and its tool-specific facts before execution.
fn policy_record(request: &ToolRequest, decided: &Decided) -> PolicyRecord {
    let (command, mcp, agent) = request.policy_fields();

    PolicyRecord {
        tool_call_id: request.call().into(),
        command,
        mcp,
        agent,
        decision: decided.decision,
        rule: decided.rule,
        why: decided.why.clone(),
        approval: decided.approval,
    }
}

/// Answers an unusable call without scheduling any worker effects.
fn invalid(id: String, why: &str) -> Message {
    let result = ToolResult::invalid(why);
    let text = result.headline();

    Message::tool(id, result, text)
}

/// A call that did not run. What the model reads says why, and what to do
/// about it; a deny may carry its program's reason.
pub(super) fn skipped(id: String, reason: Skip, why: Option<String>) -> Message {
    let mut result = ToolResult::skipped(reason);
    result.error = why;

    let advice = match reason {
        Skip::Denied => {
            "the user's policy forbids this call: do not work around it; \
             tell the user if the task needs it"
        }
        Skip::Declined => "do not run it another way without asking the user",
        Skip::NotRun => "the turn stopped before this call ran",
        _ => "",
    };

    let mut text = result.headline();
    if !advice.is_empty() {
        text.push('\n');
        text.push_str(advice);
    }

    Message::tool(id, result, text)
}
