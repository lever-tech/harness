//! A reply's calls, taken one at a time and in order.
//!
//! A call is planned, its loads are frozen, the gate decides, the decision
//! is written and synced, the target runs, the result is written. Only then
//! is the next call looked at: it may load what this one stored, and a crash
//! leaves at most one call that may have run.
//!
//! A stop, a policy program that fails, or an approval nobody can give halts
//! the reply: the calls not yet decided get `not_run` and no policy line.
use super::{Effect, Interrupt, Job, Live, Machine, Now, Outside, Ruling, Stage, ToolRequest};
use crate::{
    fold::Meaning,
    record::{Outcome, Record},
};
use lh_core::{
    conversation::{
        Call, Message, PROMPT_LIMIT, Role, SPAWN_FAILED, Skip, Status, ToolResult, listed, mounted,
    },
    error::{Error, Fact, Result},
    grant::Gate,
    policy::{self, Action, Approval},
    record::PolicyRecord,
    status::Phase,
    text,
    value::{LOADED_LIMIT, LOADS_LIMIT, Load, Ref, valid_loads},
};
use std::collections::BTreeSet;

/// Calls in a row that could not start, the last included, after which the
/// turn fails: a shell that cannot start does not start on a retry.
const START_FAILURES: usize = 3;

pub(super) struct Calls {
    calls: Vec<Call>,
    /// Calls whose arguments the reply's reader replaced, and why: they
    /// cannot run.
    replaced: Vec<(String, String)>,
    /// The call being taken.
    next: usize,
    /// Its plan, once it has one.
    taken: Option<Taken>,
    /// Names a call of this reply was to store and did not. They are refused
    /// until the reply ends: no later call reads an older value under them.
    refused: BTreeSet<String>,
    /// Why nothing more of the reply runs.
    halt: Option<Error>,
}

struct Taken {
    request: ToolRequest,
    /// Every load in order: its slot, its name, and its value unless the
    /// host still has to freeze it.
    wanted: Vec<(String, String, Option<Ref>)>,
    /// The loads once all are frozen: what the gate, the policy line and
    /// the target get.
    loads: Vec<Load>,
    /// The call before the rules of the session's own layer, when it is
    /// under any.
    asked: Option<Asked>,
    decided: Decided,
}

/// What the rules match, and how far the own layer has answered.
struct Asked {
    tool: String,
    text: String,
    gate: Gate,
}

#[derive(Default)]
struct Decided {
    decision: Option<Action>,
    /// The number from 1 of the own layer's rule that decided.
    rule: Option<u32>,
    why: Option<String>,
    approval: Option<Approval>,
    /// A program's reason for a deny, or the user's words with a decline:
    /// the model reads it.
    reason: Option<String>,
}

impl Calls {
    /// The call the next event is about.
    pub(super) fn current(&self) -> &str {
        &self.calls[self.next].id
    }

    /// What an approver is shown of the planned call: which rule asks, and
    /// every input the call would be given.
    pub(super) fn asked(&self) -> Option<Live> {
        let taken = self.taken.as_ref()?;

        Some(Live::Asked {
            call: self.current().to_owned(),
            why: taken.decided.why.clone().unwrap_or_default(),
            loads: taken.loads.clone(),
        })
    }

    /// The planned call waiting on approval, whole, for ancestors and watchers.
    pub(super) fn waiting(&self) -> Option<crate::protocol::Asked> {
        let taken = self.taken.as_ref()?;

        Some(crate::protocol::Asked {
            call: self.calls[self.next].clone(),
            why: taken.decided.why.clone().unwrap_or_default(),
            loads: taken.loads.clone(),
        })
    }

    /// Agents own the phase once no other tool's call is left.
    fn phase(&self) -> Phase {
        let remaining = &self.calls[self.next..];
        let other = remaining.iter().any(|call| call.function.name != "agent");

        match other {
            true => Phase::Tool,
            false => Phase::Agents,
        }
    }

    fn planned(&mut self) -> &mut Taken {
        self.taken.as_mut().expect("the call was planned")
    }
}

impl Taken {
    /// Puts the values the host froze where they were missing, in order.
    fn fill(&mut self, frozen: Vec<Ref>) -> std::result::Result<(), String> {
        let missing = self
            .wanted
            .iter_mut()
            .filter(|(_, _, value)| value.is_none());
        let mut frozen = frozen.into_iter();

        for (_, _, value) in missing {
            *value = frozen.next();
        }

        let whole = self.wanted.iter().all(|(_, _, value)| value.is_some());
        match whole && frozen.next().is_none() {
            true => Ok(()),
            false => Err("the files to load could not be read".into()),
        }
    }
}

impl Machine {
    /// Takes a reply's calls.
    pub(super) fn calls(
        &mut self,
        calls: Vec<Call>,
        replaced: Vec<(String, String)>,
        now: Now,
    ) -> Result<()> {
        let reply = Calls {
            calls,
            replaced,
            next: 0,
            taken: None,
            refused: BTreeSet::new(),
            halt: None,
        };

        self.take(reply, now)
    }

    /// Takes the calls from `next` on, until one has to wait: for the host
    /// to freeze a file, for a program, for the user, or for its target.
    fn take(&mut self, mut reply: Calls, now: Now) -> Result<()> {
        while reply.next < reply.calls.len() {
            if self.interrupt != Interrupt::None {
                reply.halt.get_or_insert(Error::new(Error::CANCELLED));
            }

            let id = reply.current().to_owned();

            if reply.halt.is_some() {
                self.conclude(&mut reply, skipped(id, Skip::NotRun, None))?;
                continue;
            }

            // Steps 1 and 2: plan, and resolve every name the log binds.
            let (taken, outside) = match self.plan(&reply) {
                Ok(planned) => planned,
                Err(why) => {
                    self.conclude(&mut reply, invalid(id, &why))?;
                    continue;
                }
            };
            reply.taken = Some(taken);

            if !outside.is_empty() {
                let phase = reply.phase();
                let label = reply.planned().request.label();

                self.phase(now, phase, Some(&label));
                self.effects.push(Effect::Freeze {
                    call: id,
                    sources: outside,
                });
                self.stage = Stage::Freeze(reply);
                return Ok(());
            }

            match self.gate(reply, now)? {
                Some(concluded) => reply = concluded,
                None => return Ok(()),
            }
        }

        self.end(reply, now)
    }

    /// Goes on with the reply after a step that either concluded its call
    /// or left the reply waiting in a stage.
    fn resume(&mut self, step: Option<Calls>, now: Now) -> Result<()> {
        match step {
            Some(reply) => self.take(reply, now),
            None => Ok(()),
        }
    }

    /// Plans the call being taken and resolves its loads, as far as the log
    /// can: the files the host has to freeze come back beside the plan.
    fn plan(&self, reply: &Calls) -> std::result::Result<(Taken, Vec<Outside>), String> {
        let call = &reply.calls[reply.next];

        if let Some((_, why)) = reply.replaced.iter().find(|(id, _)| *id == call.id) {
            return Err(why.clone());
        }

        let request = self.prepare(call)?;
        let grant = self.grant();
        let mut wanted = Vec::new();
        let mut outside = Vec::new();

        for (slot, name) in request.loads() {
            if reply.refused.contains(name) {
                return Err(format!(
                    "{name:?} holds nothing: the call of this reply that was to store it \
                     produced no value"
                ));
            }

            let value = match self.state.meaning(name) {
                Some(Meaning::Value(value)) => Some(value),
                Some(Meaning::Oversized(bytes)) => {
                    return Err(format!(
                        "{name:?} is {bytes} bytes, over the {} MiB load limit",
                        lh_core::value::VALUE_LIMIT / (1024 * 1024)
                    ));
                }
                Some(Meaning::Listing) => {
                    // The names this reply refused hold nothing, so the list
                    // does not offer them with a value from before it.
                    let list = self.state.listing_without(&grant.mounts(), &reply.refused);

                    outside.push(Outside::Listing(list));
                    None
                }
                Some(Meaning::Log) => {
                    outside.push(Outside::Log);
                    None
                }
                Some(Meaning::Mounted) => {
                    let found = mounted(name).or_else(|| listed(name));
                    let (mount, _) = found.expect("a mounted name has a mount");

                    if !grant.reads(mount) {
                        let mounts = match grant.mounts().as_slice() {
                            [] => "none is available now".into(),
                            names => format!("the mounts are {}", names.join(", ")),
                        };
                        return Err(format!("nothing is mounted as {mount:?} here; {mounts}"));
                    }

                    outside.push(Outside::Mounted(name.to_owned()));
                    None
                }
                None => {
                    return Err(format!(
                        "nothing is named {name:?}: load takes a stored name, the number of \
                         a call that produced a value, an attachment's name, or MOUNT/PATH; \
                         / lists them"
                    ));
                }
            };

            wanted.push((slot, name.to_owned(), value));
        }

        let taken = Taken {
            request,
            wanted,
            loads: Vec::new(),
            asked: None,
            decided: Decided::default(),
        };
        Ok((taken, outside))
    }

    /// Step 2 ended: the host froze the files, or could not.
    pub(super) fn frozen(
        &mut self,
        call: &str,
        frozen: std::result::Result<Vec<Ref>, String>,
        now: Now,
    ) -> Result<()> {
        let mut reply = match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Freeze(reply) if reply.current() == call => reply,
            other => {
                self.stage = other;
                return Ok(());
            }
        };

        // Stopped meanwhile: the call was not decided, and is not now.
        if self.interrupt != Interrupt::None {
            return self.take(reply, now);
        }

        let filled = frozen.and_then(|values| reply.planned().fill(values));

        let step = match filled {
            Ok(()) => self.gate(reply, now)?,
            Err(why) => {
                self.conclude(&mut reply, invalid(call.to_owned(), &why))?;
                Some(reply)
            }
        };
        self.resume(step, now)
    }

    /// Step 3: the rules see the plan and the frozen loads.
    fn gate(&mut self, mut reply: Calls, now: Now) -> Result<Option<Calls>> {
        let id = reply.current().to_owned();
        let taken = reply.planned();

        taken.loads = (taken.wanted.drain(..))
            .map(|(slot, name, value)| Load {
                slot,
                name,
                value: value.expect("every load is frozen before the gate"),
            })
            .collect();

        if !valid_loads(&taken.loads) {
            let why = format!(
                "too much to load: a call takes {LOADS_LIMIT} values and {} MiB together",
                LOADED_LIMIT / (1024 * 1024)
            );
            self.conclude(&mut reply, invalid(id, &why))?;
            return Ok(Some(reply));
        }

        // The own layer's plain rules answer here; loads alone, waits and
        // stops are under no rule.
        let discovery = taken.request.discovery();
        let asked = taken.request.policy_text().map(|(tool, text)| Asked {
            gate: self.grant().gate(tool, &text, discovery),
            tool: tool.to_owned(),
            text,
        });
        taken.asked = asked;

        self.consult(reply, now)
    }

    /// Step 3 goes on: the own layer's program is asked, or it has said what
    /// it says.
    fn consult(&mut self, mut reply: Calls, now: Now) -> Result<Option<Calls>> {
        let id = reply.current().to_owned();
        let phase = reply.phase();
        let taken = reply.planned();

        let Some(asked) = &taken.asked else {
            taken.decided.decision = Some(Action::Allow);
            return self.settle(reply, now);
        };

        match &asked.gate {
            Gate::Asks(asking) => {
                let profile = &self.grant().own.profile;
                let request = &taken.request;
                let label = request.label();
                let input = request.policy_input(&asked.tool, &asked.text, profile, &taken.loads);
                let program = asking.program().clone();

                self.phase(now, phase, Some(&label));
                self.effects.push(Effect::Consult {
                    call: id,
                    program,
                    input,
                });
                self.stage = Stage::Consult(reply);
                Ok(None)
            }
            Gate::Decided(found) => {
                taken.decided = Decided {
                    decision: Some(found.action),
                    rule: found.rule,
                    why: found.why.clone(),
                    approval: None,
                    reason: found.reason.clone(),
                };
                self.settle(reply, now)
            }
        }
    }

    /// A policy program ruled on the call, or could not.
    pub(super) fn ruled(&mut self, call: &str, ruling: Result<Ruling>, now: Now) -> Result<()> {
        let mut reply = match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Consult(reply) if reply.current() == call => reply,
            other => {
                self.stage = other;
                return Ok(());
            }
        };

        // Stopped meanwhile: the call was not decided, and is not now.
        if self.interrupt != Interrupt::None {
            return self.take(reply, now);
        }

        match ruling {
            Ok(Ruling { action, why }) => {
                let taken = reply.planned();
                let asked = taken.asked.take();
                let asked = asked.expect("a program was asked about the call");

                taken.asked = Some(Asked {
                    gate: asked.gate.ruled(action, why),
                    ..asked
                });
            }
            // No ruling, no decision: the reply ends with the program's failure.
            Err(error) => {
                reply.halt = Some(error);
                return self.take(reply, now);
            }
        }

        let step = self.consult(reply, now)?;
        self.resume(step, now)
    }

    /// The gate said what it says: an `ask` waits for somebody's answer.
    fn settle(&mut self, mut reply: Calls, now: Now) -> Result<Option<Calls>> {
        let taken = reply.planned();
        let asks = taken.decided.decision == Some(Action::Ask);

        if asks && self.grant().tree.attended {
            let label = taken.request.label();
            let asked = reply.asked().expect("the call was planned");

            self.phase(now, Phase::Approval, Some(&label));
            self.effects.push(Effect::Live(asked));
            self.stage = Stage::Approval(reply);
            return Ok(None);
        }

        self.decide(reply, now)
    }

    pub(super) fn answer(
        &mut self,
        call: &str,
        approval: Approval,
        note: Option<String>,
        now: Now,
    ) -> Result<()> {
        match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Approval(mut reply) if reply.current() == call => {
                // Words with a decline are for the model, as a prompt's
                // are, and within a prompt's bounds.
                if approval == Approval::Deny {
                    let note = note.filter(|note| text::valid(note, PROMPT_LIMIT));
                    reply.planned().decided.reason = note;
                }

                self.answered(reply, approval, now)
            }
            other => {
                self.stage = other;
                Ok(())
            }
        }
    }

    pub(super) fn answered(
        &mut self,
        mut reply: Calls,
        approval: Approval,
        now: Now,
    ) -> Result<()> {
        reply.planned().decided.approval = Some(approval);

        let step = self.decide(reply, now)?;
        self.resume(step, now)
    }

    /// Steps 4 and 5: the decision is written with the frozen loads, and a
    /// call it lets through goes to its target once the line is on disk.
    /// From that line on the call may have run.
    fn decide(&mut self, mut reply: Calls, now: Now) -> Result<Option<Calls>> {
        let id = reply.current().to_owned();
        let phase = reply.phase();
        let taken = reply.planned();
        let decided = &taken.decided;

        let skip = policy::skip_reason(decided.decision, decided.approval)?;
        let reason = decided.reason.clone();

        self.append(Record::Policy(policy_record(taken)))?;

        if let Some(skip) = skip {
            match skip {
                Skip::ApprovalRequired => reply.halt = Some(Error::new(Error::APPROVAL_REQUIRED)),
                // The approver stopped the turn instead of answering.
                Skip::NotRun => reply.halt = Some(Error::new(Error::CANCELLED)),
                _ => {}
            }

            self.conclude(&mut reply, skipped(id, skip, reason))?;
            return Ok(Some(reply));
        }

        let mut request = taken.request.clone();
        self.send(&mut request)?;

        let job = Job {
            ordinal: self.state.ordinal(&id).ok_or(Error::new("UnknownCall"))?,
            loads: std::mem::take(&mut taken.loads),
            request,
            grant: self.grant().clone(),
        };
        let label = job.request.label();

        self.phase(now, phase, Some(&label));
        self.effects.push(Effect::Sync);
        self.effects.push(Effect::Run(Box::new(job)));
        self.stage = Stage::Run(reply);
        Ok(None)
    }

    /// Step 6: the target's result, or why the call could not start.
    pub(super) fn ran(
        &mut self,
        call: &str,
        ran: std::result::Result<Box<Message>, String>,
        now: Now,
    ) -> Result<()> {
        let mut reply = match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Run(reply) if reply.current() == call => reply,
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
                    reply.halt.get_or_insert(stop);
                }

                if let Some(stop) = self.start_failures(&message) {
                    reply.halt.get_or_insert(stop);
                }
                *message
            }
            Err(why) => invalid(call.to_owned(), &why),
        };

        self.conclude(&mut reply, message)?;
        self.take(reply, now)
    }

    /// Why the turn stops after `message`, when it ends [`START_FAILURES`]
    /// calls in a row that could not start. The model's own messages between
    /// them do not break the row; a person's do.
    fn start_failures(&self, message: &Message) -> Option<Error> {
        if !could_not_start(message) {
            return None;
        }

        let earlier = (self.state.context().iter().rev())
            .map(|slot| &slot.message)
            .filter(|message| message.role != Role::Assistant)
            .take_while(|message| could_not_start(message))
            .count();

        if earlier + 1 < START_FAILURES {
            return None;
        }

        let last = message.content.as_deref().unwrap_or_default();
        let last = text::prefix(last.lines().next().unwrap_or_default(), 200);
        let stop = Error::new(SPAWN_FAILED)
            .with(Fact::Detail(
                "calls",
                format!("{START_FAILURES} in a row could not start"),
            ))
            .with(Fact::Detail("last", last.into()));

        Some(stop)
    }

    /// Writes the result of the call being taken and moves to the next.
    ///
    /// The name the call was to store is bound here, by the result line and
    /// only to a value: a target knows no names. Without a value the name is
    /// refused for the rest of the reply.
    fn conclude(&mut self, reply: &mut Calls, mut message: Message) -> Result<()> {
        let store = reply.calls[reply.next].store();

        if let Some(result) = &mut message.result {
            result.bound = store.clone().filter(|_| result.value.is_some());

            if let Some(name) = store {
                match result.bound {
                    Some(_) => reply.refused.remove(&name),
                    None => reply.refused.insert(name),
                };
            }
        }

        self.message(message)?;
        reply.taken = None;
        reply.next += 1;
        Ok(())
    }

    /// Every call of the reply has its result.
    fn end(&mut self, reply: Calls, now: Now) -> Result<()> {
        if self.steered() {
            return self.steer_on(now);
        }
        if self.interrupt != Interrupt::None {
            return self.finish(Outcome::Cancelled, None, now);
        }

        match reply.halt {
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
}

/// The decision as the log keeps it: what was decided, by which rule, on
/// which facts of the call, and every load as it was frozen.
fn policy_record(taken: &Taken) -> PolicyRecord {
    let (command, mcp, agent) = taken.request.policy_fields();
    let decided = &taken.decided;

    PolicyRecord {
        tool_call_id: taken.request.call().into(),
        command,
        mcp,
        agent,
        decision: decided.decision,
        // No layer but the session's own decides.
        layer: 0,
        rule: decided.rule,
        why: decided.why.clone(),
        approval: decided.approval,
        loads: taken.loads.clone(),
    }
}

/// Whether `message` is the result of a call whose program never started.
fn could_not_start(message: &Message) -> bool {
    let result = message.result.as_ref();

    result.is_some_and(|result| {
        result.status == Status::Failed && result.error.as_deref() == Some(SPAWN_FAILED)
    })
}

/// Answers a call that cannot run, without a target.
fn invalid(id: String, why: &str) -> Message {
    let result = ToolResult::invalid(why);
    let text = result.headline();

    Message::tool(id, result, text)
}

/// A call that did not run. What the model reads says why, and what to do
/// about it; a deny may carry its program's reason. A user who declined in
/// words has said what to do.
pub(super) fn skipped(id: String, reason: Skip, why: Option<String>) -> Message {
    let mut result = ToolResult::skipped(reason);
    result.error = why;

    let advice = match reason {
        Skip::Denied => {
            "the user's policy forbids this call: do not work around it; \
             tell the user if the task needs it"
        }
        Skip::Declined if result.error.is_some() => "",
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
