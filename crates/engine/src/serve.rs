//! The session worker's run loop. Native code owns resources and publication,
//! never a second tool/input controller or restart loop.
use crate::{
    Engine, Run,
    host::{Boundary, Host},
    input::{Accepted, Completion, Input, Intent, eligible},
    model::log,
};
use lh_core::{
    conversation::{Message, Role},
    error::{Error, Result},
    event::Task,
    record::{Outcome, Record},
};

impl Engine {
    /// Serve an admitted task and its eligible follow-ups on the same engine
    /// and host. Each continuation gets fresh run state and passes the
    /// durable-Done fence before the native host publishes it.
    pub fn serve(
        &mut self,
        host: &mut dyn Host,
        mut task: Task,
        mut initial: Option<Accepted>,
    ) -> Result<Outcome> {
        let mut input = Input::default();
        loop {
            let started = host.now();
            let mut run = Run::default();
            let first = initial.take();
            let result = host
                .begin_run(&task, first.as_ref())
                .and_then(|()| {
                    if let Some(first) = first {
                        let id = host
                            .history()
                            .inputs
                            .pending()
                            .find(|p| p.client == first.id.client && p.id == first.id.id)
                            .ok_or(Error::new("InvalidInputIdentity"))?
                            .input;
                        input.accept(vec![id])?;
                    }
                    Ok(())
                })
                .and_then(|()| self.recover(host))
                .and_then(|()| run.boundary(host, Boundary::Step))
                .and_then(|()| self.execute(host, &mut run, &task, &mut input));
            let accepted = input.accept(run.inputs.take());
            let result = result.and_then(|outcome| accepted.map(|()| outcome));
            let children = self.finish_children(host, &mut run, &result);
            let result = match (result, children) {
                (Ok(Outcome::Completed), Ok(true)) => Ok(Outcome::ApprovalRequired),
                (Ok(_), Err(error)) => Err(error),
                (Err(primary), Err(secondary)) => {
                    let _ = host.diagnose(secondary);
                    Err(primary)
                }
                (result, _) => result,
            };
            host.release_children();
            let result = result.map_err(|error| host.failure(error));
            let drained = host.drain();
            let result = match (result, drained) {
                (Err(primary), Err(secondary)) => {
                    let _ = host.diagnose(secondary);
                    Err(primary)
                }
                (result, Ok(())) => result,
                (Ok(_), Err(error)) => Err(error),
            };
            let result = result.map_err(|error| host.diagnose(error));
            crate::admission::service(host);
            let mut done = Record::done(&result, host.now().since(started));
            host.stamp_done(&mut done);
            let recorded =
                host.history().open && host.append(done.clone()).is_ok() && !host.failed();
            let end = Completion {
                result,
                done,
                recorded,
            };
            host.end_run(&end);
            // This Idle is an admission transaction: the native mailbox seals
            // the just-finished interval and returns its unconsumed input.
            crate::admission::service(host);
            let inbox = host.next(Boundary::Idle { due: None });
            input.accept(inbox.inputs)?;
            if let Some(settings) = inbox.settings {
                self.configure(settings);
            }
            let follow = eligible(&end, inbox.intent, inbox.close) && input.first().is_some();
            let next = follow.then(|| {
                let pending = host
                    .history()
                    .inputs
                    .get(input.first().expect("nonempty follow-up"))
                    .expect("selected pending input");
                Accepted {
                    id: crate::input::Id {
                        client: pending.client.clone(),
                        id: pending.id,
                    },
                    text: pending.text.to_string(),
                }
            });
            let continued = host.transition(&end, next.as_ref(), inbox.intent == Intent::Force)?;
            if !continued {
                input.clear();
                return end.result;
            }
            let first = next.expect("host continues only an offered follow-up");
            task = Task::Prompt(first.text.clone());
            initial = Some(first);
        }
    }
    fn execute(
        &self,
        host: &mut dyn Host,
        run: &mut Run,
        task: &Task,
        input: &mut Input,
    ) -> Result<Outcome> {
        match task {
            Task::Prompt(prompt) => {
                self.auto_compact(
                    host,
                    run,
                    lh_core::compaction::estimate(&[Message::text(Role::User, prompt.clone())]),
                )?;
                if input.first().is_some() {
                    Self::insert(host, input)?;
                } else {
                    log(
                        host,
                        Record::Message {
                            input: None,
                            message: Message::text(Role::User, prompt.clone()),
                        },
                    )?;
                }
                self.steps(host, run, input)
            }
            Task::Compact(text) => {
                self.compact(host, run, text.as_deref())?;
                if self.deliver(host, run, input)? {
                    self.steps(host, run, input)
                } else {
                    Ok(Outcome::Completed)
                }
            }
        }
    }
    fn insert(host: &mut dyn Host, input: &mut Input) -> Result<()> {
        let input_id = input.first().expect("pending input");
        let pending = host
            .history()
            .inputs
            .get(input_id)
            .ok_or(Error::new("InvalidInputIdentity"))?;
        let id = crate::input::Id {
            client: pending.client.clone(),
            id: pending.id,
        };
        let record = Record::Message {
            input: Some(input_id),
            message: Message::text(Role::User, pending.text.to_string()),
        };
        host.delivering(&id)?;
        host.append(record.clone())?;
        // Identity retires immediately after the write, before fallible output.
        host.consumed(&id);
        input.consumed();
        host.observe(lh_core::event::Event::Record(record))
    }
    fn deliver(&self, host: &mut dyn Host, run: &mut Run, input: &mut Input) -> Result<bool> {
        input.accept(run.inputs.take())?;
        let mut delivered = false;
        loop {
            crate::admission::service(host);
            let inbox = host.next(Boundary::Step);
            input.accept(inbox.inputs)?;
            if inbox.intent != Intent::Run || inbox.close {
                return Err(Error::new(Error::CANCELLED));
            }
            if input.first().is_none() {
                if delivered {
                    host.sync_inputs()?;
                }
                return Ok(delivered);
            }
            let pending = host
                .history()
                .inputs
                .get(input.first().expect("pending input"))
                .ok_or(Error::new("InvalidInputIdentity"))?;
            let incoming = lh_core::compaction::estimate(&[Message::text(
                Role::User,
                pending.text.to_string(),
            )]);
            self.auto_compact(host, run, incoming)?;
            Self::insert(host, input)?;
            delivered = true;
        }
    }
    fn steps(&self, host: &mut dyn Host, run: &mut Run, input: &mut Input) -> Result<Outcome> {
        loop {
            self.deliver(host, run, input)?;
            self.auto_compact(host, run, 0)?;
            let response = self.call(host, run)?;
            let calls = response.message.tool_calls.clone();
            log(
                host,
                Record::Message {
                    input: None,
                    message: response.message,
                },
            )?;
            let (calls, replaced) = if calls.is_empty() {
                if self.deliver(host, run, input)? {
                    continue;
                }
                match self.waiting(host)? {
                    Some(wait) => (vec![wait], Vec::new()),
                    None => return Ok(Outcome::Completed),
                }
            } else {
                (calls, response.replaced)
            };
            if self.batch(host, run, &calls, &replaced)? {
                return Ok(Outcome::ApprovalRequired);
            }
            self.auto_compact(host, run, 0)?;
        }
    }
}
