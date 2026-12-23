//! A reply's calls, taken one at a time and in order.
//!
//! A call is planned, its loads are frozen, the gate decides, the decision
//! is written and synced, the target runs, the result is written. Only then
//! is the next call looked at: it may load what this one stored, and a crash
//! leaves at most one call that may have run.
//!
//! A stop, a policy program that fails, or an approval nobody can give halts
//! the reply: the calls not yet decided get `not_run` and no policy line.
use super::{Effect, Interrupt, Job, Machine, Now, Outside, Ruling, Stage, ToolRequest};
use crate::fold::Meaning;
use lh_client::protocol::Live;
use lh_client::record::{Outcome, Record};
use lh_core::tool::Builtin;
use lh_core::{
    conversation::{
        Call, End, PROMPT_LIMIT, Role, SPAWN_FAILED, Skip, ToolMessage, ToolResult, listed, mounted,
    },
    error::{Error, Fact, Result},
    grant::{Finding, Gate},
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
    /// Names a call of this reply was to store and did not. They are refused
    /// until the reply ends: no later call reads an older value under them.
    refused: BTreeSet<String>,
    /// Why nothing more of the reply runs.
    halt: Option<Error>,
}

/// The call being taken, as planned.
pub(super) struct Planned {
    request: ToolRequest,
    /// Every load in order: its slot, its name, and its value unless the
    /// host still has to freeze it.
    wanted: Vec<(String, String, Option<Ref>)>,
}

/// The planned call with every load frozen: what the gate, the policy line
/// and the target get.
pub(super) struct Frozen {
    request: ToolRequest,
    loads: Vec<Load>,
}

impl Calls {
    /// The call the next event is about.
    pub(super) fn current(&self) -> &str {
        &self.calls[self.next].id
    }

    /// What an approver is shown of the call `found` asks about: which rule
    /// asks, and every input the call would be given.
    pub(super) fn asked(&self, frozen: &Frozen, found: &Finding) -> Live {
        Live::Asked {
            call: self.current().to_owned(),
            why: found.why.clone().unwrap_or_default(),
            loads: frozen.loads.clone(),
        }
    }

    /// The same call, whole, for ancestors and watchers.
    pub(super) fn waiting(&self, frozen: &Frozen, found: &Finding) -> lh_client::protocol::Asked {
        lh_client::protocol::Asked {
            call: self.calls[self.next].clone(),
            why: found.why.clone().unwrap_or_default(),
            loads: frozen.loads.clone(),
        }
    }

    /// Agents own the phase once no other tool's call is left.
    fn phase(&self) -> Phase {
        let remaining = &self.calls[self.next..];
        let other = |call: &Call| call.builtin() != Some(Builtin::Agent);
        let other = remaining.iter().any(other);

        match other {
            true => Phase::Tool,
            false => Phase::Agents,
        }
    }
}

impl Planned {
    /// The call with the values the host froze where they were missing, in
    /// order: every load has one, and none is left over.
    fn frozen(self, values: Vec<Ref>) -> std::result::Result<Frozen, String> {
        let mut values = values.into_iter();
        let loads: Option<Vec<Load>> = (self.wanted.into_iter())
            .map(|(slot, name, value)| {
                let value = value.or_else(|| values.next())?;
                Some(Load { slot, name, value })
            })
            .collect();

        match loads {
            Some(loads) if values.next().is_none() => Ok(Frozen {
                request: self.request,
                loads,
            }),
            _ => Err("the files to load could not be read".into()),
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
            let (planned, outside) = match self.plan(&reply) {
                Ok(planned) => planned,
                Err(why) => {
                    self.conclude(&mut reply, invalid(id, &why))?;
                    continue;
                }
            };

            if !outside.is_empty() {
                let label = planned.request.label();

                self.phase(now, reply.phase(), Some(&label));
                self.effects.push(Effect::Freeze {
                    call: id,
                    sources: outside,
                });
                self.stage = Stage::Freeze(reply, planned);
                return Ok(());
            }

            match self.gate(reply, planned, Ok(Vec::new()), now)? {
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
    fn plan(&self, reply: &Calls) -> std::result::Result<(Planned, Vec<Outside>), String> {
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

                    outside.push(Outside::Text(list));
                    None
                }
                Some(Meaning::Chat(turn)) => {
                    let Some(chat) = self.state.chat(turn) else {
                        return Err(no_turn(name, &self.state.chat_turns()));
                    };

                    outside.push(Outside::Text(chat));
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
                        "nothing is named {name:?}: read takes a stored name, the number of \
                         a call that produced a value, an attachment's name, MOUNT/PATH, \
                         /chat or /chat/N; / lists them"
                    ));
                }
            };

            wanted.push((slot, name.to_owned(), value));
        }

        Ok((Planned { request, wanted }, outside))
    }

    /// Step 2 ended: the host froze the files, or could not.
    pub(super) fn frozen(
        &mut self,
        call: &str,
        frozen: std::result::Result<Vec<Ref>, String>,
        now: Now,
    ) -> Result<()> {
        let (reply, planned) = match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Freeze(reply, planned) if reply.current() == call => (reply, planned),
            other => {
                self.stage = other;
                return Ok(());
            }
        };

        // Stopped meanwhile: the call was not decided, and is not now.
        if self.interrupt != Interrupt::None {
            return self.take(reply, now);
        }

        let step = self.gate(reply, planned, frozen, now)?;
        self.resume(step, now)
    }

    /// Step 3: the rules of the session's own layer see the plan and the
    /// frozen loads. They answer, or their program is asked.
    fn gate(
        &mut self,
        mut reply: Calls,
        planned: Planned,
        frozen: std::result::Result<Vec<Ref>, String>,
        now: Now,
    ) -> Result<Option<Calls>> {
        let id = reply.current().to_owned();
        let frozen = frozen.and_then(|values| planned.frozen(values));
        let frozen = match frozen {
            Ok(frozen) if valid_loads(&frozen.loads) => Ok(frozen),
            Ok(_) => Err(format!(
                "too much to load: a call takes {LOADS_LIMIT} values and {} MiB together",
                LOADED_LIMIT / (1024 * 1024)
            )),
            Err(why) => Err(why),
        };
        let frozen = match frozen {
            Ok(frozen) => frozen,
            Err(why) => {
                self.conclude(&mut reply, invalid(id, &why))?;
                return Ok(Some(reply));
            }
        };

        // Loads alone, waits and stops are under no rule.
        let Some((tool, text)) = frozen.request.policy_text() else {
            return self.decide(reply, frozen, Finding::allowed(), None, now);
        };

        match self.grant().gate(tool, &text, frozen.request.discovery()) {
            Gate::Decided(found) => self.settle(reply, frozen, found, now),
            Gate::Asks(asking) => {
                let request = &frozen.request;
                let profile = &self.grant().own.profile;
                let input = request.policy_input(tool, &text, profile, &frozen.loads);
                let label = request.label();

                self.phase(now, reply.phase(), Some(&label));
                self.effects.push(Effect::Consult {
                    call: id,
                    program: asking.program().clone(),
                    input,
                });
                self.stage = Stage::Consult(reply, frozen, asking);
                Ok(None)
            }
        }
    }

    /// A policy program ruled on the call, or could not.
    pub(super) fn ruled(&mut self, call: &str, ruling: Result<Ruling>, now: Now) -> Result<()> {
        let (mut reply, frozen, asking) = match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Consult(reply, frozen, asking) if reply.current() == call => {
                (reply, frozen, asking)
            }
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
                let step = self.settle(reply, frozen, asking.ruled(action, why), now)?;
                self.resume(step, now)
            }
            // No ruling, no decision: the reply ends with the program's failure.
            Err(error) => {
                reply.halt = Some(error);
                self.take(reply, now)
            }
        }
    }

    /// The gate said what it says: an `ask` waits for somebody's answer.
    fn settle(
        &mut self,
        reply: Calls,
        frozen: Frozen,
        found: Finding,
        now: Now,
    ) -> Result<Option<Calls>> {
        if found.action == Action::Ask && self.grant().tree.attended {
            let label = frozen.request.label();

            self.phase(now, Phase::Approval, Some(&label));
            self.effects
                .push(Effect::Live(reply.asked(&frozen, &found)));
            self.stage = Stage::Approval(reply, frozen, found);
            return Ok(None);
        }

        self.decide(reply, frozen, found, None, now)
    }

    pub(super) fn answer(
        &mut self,
        call: &str,
        approval: Approval,
        note: Option<String>,
        now: Now,
    ) -> Result<()> {
        match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Approval(reply, frozen, mut found) if reply.current() == call => {
                // Words with a decline are for the model, as a prompt's
                // are, and within a prompt's bounds.
                if approval == Approval::Deny {
                    found.reason = note.filter(|note| text::valid(note, PROMPT_LIMIT));
                }

                let step = self.decide(reply, frozen, found, Some(approval), now)?;
                self.resume(step, now)
            }
            other => {
                self.stage = other;
                Ok(())
            }
        }
    }

    /// Steps 4 and 5: the decision is written with the frozen loads, and a
    /// call it lets through goes to its target once the line is on disk.
    /// From that line on the call may have run.
    fn decide(
        &mut self,
        mut reply: Calls,
        frozen: Frozen,
        found: Finding,
        approval: Option<Approval>,
        now: Now,
    ) -> Result<Option<Calls>> {
        let id = reply.current().to_owned();
        let skip = policy::skip_reason(Some(found.action), approval)?;
        let (command, mcp, agent) = frozen.request.policy_fields();

        self.append(Record::Policy(PolicyRecord {
            tool_call_id: id.clone(),
            command,
            mcp,
            agent,
            decision: Some(found.action),
            // No layer but the session's own decides.
            layer: 0,
            rule: found.rule,
            why: found.why,
            approval,
            loads: frozen.loads.clone(),
        }))?;

        if let Some(skip) = skip {
            match skip {
                Skip::ApprovalRequired => reply.halt = Some(Error::new(Error::APPROVAL_REQUIRED)),
                // The approver stopped the turn instead of answering.
                Skip::NotRun => reply.halt = Some(Error::new(Error::CANCELLED)),
                _ => {}
            }

            self.conclude(&mut reply, skipped(id, skip, found.reason))?;
            return Ok(Some(reply));
        }

        let Frozen { mut request, loads } = frozen;
        self.send(&mut request)?;

        let job = Job {
            ordinal: self.state.ordinal(&id).ok_or(Error::new("UnknownCall"))?,
            loads,
            request,
            grant: self.grant().clone(),
        };
        let label = job.request.label();

        self.phase(now, reply.phase(), Some(&label));
        self.effects.push(Effect::Sync);
        self.effects.push(Effect::Run(Box::new(job)));
        self.stage = Stage::Run(reply);
        Ok(None)
    }

    /// Step 6: the target's result, or why the call could not start.
    pub(super) fn ran(
        &mut self,
        call: &str,
        ran: std::result::Result<Box<ToolMessage>, String>,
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
                if let Some(stop) = message.result.stop() {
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
    fn start_failures(&self, message: &ToolMessage) -> Option<Error> {
        if !could_not_start(&message.result) {
            return None;
        }

        let earlier = (self.state.context().iter().rev())
            .map(|slot| &slot.message)
            .filter(|message| message.role() != Role::Assistant)
            .take_while(|message| message.result().is_some_and(could_not_start))
            .count();

        if earlier + 1 < START_FAILURES {
            return None;
        }

        let last = message.content.lines().next().unwrap_or_default();
        let last = text::prefix(last, 200);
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
    fn conclude(&mut self, reply: &mut Calls, mut message: ToolMessage) -> Result<()> {
        let store = reply.calls[reply.next].store();
        let result = &mut message.result;

        result.bound = store.clone().filter(|_| result.value.is_some());

        if let Some(name) = store {
            match result.bound {
                Some(_) => reply.refused.remove(&name),
                None => reply.refused.insert(name),
            };
        }

        self.message(message.into())?;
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

/// Whether `message` is the result of a call whose program never started.
fn could_not_start(result: &ToolResult) -> bool {
    matches!(&result.end, End::Failed { error, .. } if error == SPAWN_FAILED)
}

/// Answers a call that cannot run, without a target.
fn invalid(id: String, why: &str) -> ToolMessage {
    let result = ToolResult::invalid(why);
    let text = result.headline();

    ToolMessage::new(id, result, text)
}

/// A call that did not run. What the model reads says why, and what to do
/// about it; a deny may carry its program's reason. A user who declined in
/// words has said what to do.
pub(super) fn skipped(id: String, reason: Skip, why: Option<String>) -> ToolMessage {
    let advice = match reason {
        Skip::Denied => {
            "the user's policy forbids this call: do not work around it; \
             tell the user if the task needs it"
        }
        Skip::Declined if why.is_some() => "",
        Skip::Declined => "do not run it another way without asking the user",
        Skip::NotRun => "the turn stopped before this call ran",
        Skip::ApprovalRequired | Skip::Invalid => "",
    };

    let result = ToolResult::skipped(reason, why);
    let mut text = result.headline();
    if !advice.is_empty() {
        text.push('\n');
        text.push_str(advice);
    }

    ToolMessage::new(id, result, text)
}

/// Why `name` reads no turn of the chat: which turns it has.
fn no_turn(name: &str, turns: &[u64]) -> String {
    match (turns.first(), turns.last()) {
        (Some(first), Some(last)) => {
            format!("{name:?} is no turn of the chat: it has turns {first} to {last}")
        }
        _ => format!("{name:?} is no turn of the chat: it has none yet"),
    }
}
