//! Portable child-send validation. Native code supplies captured activity
//! facts and bounded loaded bytes; it cannot choose profiles or waits.
use crate::tools::AgentCall;
use lh_config::settings::Profile;
use lh_core::{
    conversation::{AgentAction, AgentArguments},
    record::Child,
};
use std::collections::{BTreeMap, BTreeSet};

pub fn resolve_agent(
    profile_settings: &Profile,
    children: &BTreeMap<String, Child>,
    running: &BTreeSet<String>,
    external: &BTreeSet<String>,
    id: &str,
    args: &AgentArguments,
) -> Result<AgentCall, String> {
    let call = |action| AgentCall {
        tool_call_id: id.into(),
        action,
        store: args.store.clone(),
    };
    let known = |name: &String| match children.contains_key(name) {
        true => Ok(()),
        false => Err(
            match children.keys().cloned().collect::<Vec<_>>().as_slice() {
                [] => format!("no child is named {name:?}: none has been started"),
                names => format!(
                    "no child is named {name:?}; the children are {}",
                    names.join(", ")
                ),
            },
        ),
    };
    let (name, profile, prompt, load) = match &args.action {
        AgentAction::Send {
            name,
            profile,
            prompt,
            load,
        } => (name, profile, prompt, load),
        AgentAction::Wait { names, timeout } => {
            names.iter().try_for_each(known)?;
            if children.is_empty() {
                return Err("no child has been started: there is nothing to wait for".into());
            }
            let names = match names.is_empty() {
                true => children.keys().cloned().collect(),
                false => names.clone(),
            };
            let timeout = *timeout;
            return Ok(call(AgentAction::Wait { names, timeout }));
        }
        AgentAction::Stop { name } => {
            known(name)?;
            return Ok(call(args.action.clone()));
        }
    };
    let child = children.get(name);
    let send = |profile: Option<&String>, prompt: &str| {
        call(AgentAction::Send {
            name: name.clone(),
            profile: profile.cloned(),
            prompt: prompt.into(),
            load: load.clone(),
        })
    };
    let profile = profile.as_ref().or(child.map(|child| &child.profile));
    // Names are exact in lh, but a case-folding disk stores both in one
    // directory: a child is never started under a name that folds to another.
    if child.is_none()
        && let Some(existing) = children.keys().find(|key| key.eq_ignore_ascii_case(name))
    {
        return Err(format!(
            "{name} differs only in case from {existing}: use {existing}, or another name"
        ));
    }
    let allowed = &profile_settings.agents;
    let profiles = match allowed.as_slice() {
        [] => "no profile is available now".into(),
        names => format!("the profiles are {}", names.join(", ")),
    };
    let profile = match (profile, child) {
        (Some(given), Some(child)) if *given != child.profile => {
            return Err(format!(
                "{name} runs profile {:?}: leave profile out",
                child.profile
            ));
        }
        (Some(profile), _) => profile,
        (None, _) => {
            return Err(format!(
                "{name} is a new child: give its profile; {profiles}"
            ));
        }
    };
    if !allowed.contains(profile) {
        return Err(format!(
            "profile {profile:?} cannot be started here; {profiles}"
        ));
    }
    if running.contains(name) {
        return Err(format!(
            "{name} is still on its last message: wait for it, or stop it"
        ));
    }
    if external.contains(name) {
        return Err(format!(
            "{name} is busy: the user is talking to it in another window; wait for it"
        ));
    }
    let cap = profile_settings.max_running_agents.0 as usize;
    if running.len() >= cap {
        let noun = if cap == 1 { "child" } else { "children" };
        return Err(format!(
            "{cap} {noun} already running, the most this profile allows: wait for one first"
        ));
    }
    Ok(send(Some(profile), prompt))
}

/// A wait concerns only children running at its entry. An already idle child
/// cannot prematurely finish a later wait for other accepted work.
pub struct ChildWait {
    started: BTreeSet<String>,
}
impl ChildWait {
    pub fn new(running: BTreeSet<String>) -> Self {
        Self { started: running }
    }
    pub fn finished(&self, running: &BTreeSet<String>) -> Option<String> {
        self.started.difference(running).next().cloned()
    }
    pub fn ready(&self, running: &BTreeSet<String>) -> bool {
        self.started.is_empty() || self.finished(running).is_some()
    }
}

/// Captured native activity, not permission to send or a blocking wait.
#[derive(Clone, Debug, Default)]
pub struct ChildActivity {
    pub running: BTreeSet<String>,
    pub external: BTreeSet<String>,
    pub approval_required: bool,
    pub delegated: BTreeSet<lh_core::record::Dispatch>,
}
impl ChildActivity {
    fn active(&self, names: &[String]) -> BTreeSet<String> {
        names
            .iter()
            .filter(|n| self.running.contains(*n) || self.external.contains(*n))
            .cloned()
            .collect()
    }
}
/// The same evidence-only repair for idle reopen and a running engine. This
/// never repairs authored IDs, creates an input, or authorizes an effect.
pub fn child_repairs(
    history: &lh_core::history::History,
    delegated: &BTreeSet<lh_core::record::Dispatch>,
) -> Vec<lh_core::record::Record> {
    history
        .unresolved_children()
        .filter_map(|(name, profile, dispatch)| {
            (delegated.contains(dispatch) && history.dispatches.get(name) != Some(dispatch))
                .then_some(lh_core::record::Record::Child {
                    name: name.into(),
                    profile: profile.into(),
                    dispatch: Some(dispatch.clone()),
                })
        })
        .collect()
}
impl crate::Engine {
    fn children(
        &self,
        host: &mut dyn crate::host::Host,
        names: &[String],
    ) -> lh_core::error::Result<ChildActivity> {
        if names.is_empty() {
            return host.probe(&[], &[]);
        }
        let mut activity = ChildActivity::default();
        for chunk in names.chunks(16) {
            let next = host.probe(chunk, &[])?;
            activity.running.extend(next.running);
            activity.external.extend(next.external);
            activity.approval_required |= next.approval_required;
        }
        Ok(activity)
    }
    /// Recover evidence, never dispatch. Parent publication and child admission
    /// are two journals: only the exact child's durable Accepted authorizes a
    /// missing parent association, irrespective of tracing or prompt equality.
    pub(crate) fn recover(&self, host: &mut dyn crate::host::Host) -> lh_core::error::Result<()> {
        use lh_core::{conversation::Message, record::Record};
        let pending: Vec<_> = host
            .history()
            .transcript
            .pending()
            .iter()
            .cloned()
            .collect();
        let queries: Vec<_> = host
            .history()
            .unresolved_children()
            .map(|(name, _, dispatch)| (name.to_owned(), dispatch.clone()))
            .collect();
        for queries in queries.chunks(16) {
            let facts = host.probe(&[], queries)?;
            for record in child_repairs(host.history(), &facts.delegated) {
                crate::model::log(host, record)?;
            }
        }
        for id in pending {
            let mut result = host.history().unfinished(&id);
            let mut text = result.headline();
            // A native file is not permission. The original allow reserved this
            // exact slot; authored/rebound IDs cannot even query for one.
            if let Some(number) = host.history().call_artifact(&id) {
                result.artifact = host.saved_output(number);
                if result.artifact.is_some() {
                    text += &format!("\nload \"{number}\" for the output so far");
                }
            }
            crate::model::log(
                host,
                Record::Message {
                    input: None,
                    message: Message::tool(id, result, text),
                },
            )?;
        }
        Ok(())
    }
    pub(crate) fn agent_ready(
        &self,
        host: &mut dyn crate::host::Host,
        call: &AgentCall,
    ) -> lh_core::error::Result<Result<AgentCall, String>> {
        let names = match &call.action {
            AgentAction::Send { name, .. } => vec![name.clone()],
            AgentAction::Wait { .. } | AgentAction::Stop { .. } => Vec::new(),
        };
        let activity = self.children(host, &names)?;
        Ok(resolve_agent(
            &self.settings.profile,
            &host.history().children,
            &activity.running,
            &activity.external,
            &call.tool_call_id,
            &AgentArguments {
                action: call.action.clone(),
                store: call.store.clone(),
            },
        ))
    }
    /// The sole child wait loop. Native completions contain captured facts;
    /// every cancellable interval still services admissions and projections.
    /// Returns the child the wait ended on while the others still run.
    pub(crate) fn await_children(
        &self,
        host: &mut dyn crate::host::Host,
        run: &mut crate::Run,
        call: &AgentCall,
    ) -> lh_core::error::Result<Option<String>> {
        let (names, timeout, stopping) = match &call.action {
            AgentAction::Send { .. } => return Ok(None),
            AgentAction::Wait { names, timeout } => {
                (names.clone(), timeout.map(|s| u64::from(s) * 1000), false)
            }
            AgentAction::Stop { name } => {
                host.stop_child(name);
                (vec![name.clone()], Some(2_000), true)
            }
        };
        self.wait_for(host, run, &names, timeout, stopping, false)
    }
    fn wait_for(
        &self,
        host: &mut dyn crate::host::Host,
        run: &mut crate::Run,
        names: &[String],
        timeout: Option<u64>,
        stopping: bool,
        all: bool,
    ) -> lh_core::error::Result<Option<String>> {
        let deadline = timeout.map(|ms| host.now().after(ms));
        let mut watch = host.watch_children(names)?;
        host.children_waiting(true);
        let result = (|| {
            let first = self.children(host, names)?.active(names);
            let wait = ChildWait::new(first);
            loop {
                run.boundary(host, crate::host::Boundary::Step)?;
                let active = self.children(host, names)?.active(names);
                let ready = if all {
                    active.is_empty()
                } else {
                    wait.ready(&active)
                };
                if ready
                    || (!all && !stopping && run.inputs.first().is_some())
                    || deadline.is_some_and(|until| host.now() >= until)
                {
                    let others = !all && !active.is_empty();
                    return Ok(ready
                        .then(|| wait.finished(&active))
                        .flatten()
                        .filter(|_| others));
                }
                run.boundary(
                    host,
                    crate::host::Boundary::Child {
                        watch,
                        until: deadline,
                        stopped: run.stopped,
                    },
                )?;
                host.unwatch_children(watch);
                // A pathname/owner may now be different. Re-register before
                // the next snapshot, retaining the original entry set above.
                watch = host.watch_children(names)?;
            }
        })();
        host.children_waiting(false);
        host.unwatch_children(watch);
        result
    }

    pub(crate) fn finish_children(
        &self,
        host: &mut dyn crate::host::Host,
        run: &mut crate::Run,
        result: &lh_core::error::Result<lh_core::record::Outcome>,
    ) -> lh_core::error::Result<bool> {
        let names: Vec<_> = host.history().children.keys().cloned().collect();
        if names.is_empty() {
            return Ok(false);
        }
        let activity = self.children(host, &names)?;
        let owned: Vec<_> = activity.running.iter().cloned().collect();
        let cancelled = result
            .as_ref()
            .is_err_and(|error| error.name() == lh_core::error::Error::CANCELLED);
        let mut waited: lh_core::error::Result<Option<String>> = Ok(None);
        if (cancelled || *result == Ok(lh_core::record::Outcome::ApprovalRequired))
            && !owned.is_empty()
        {
            // Approval completion waits for all owned children. A stop/force
            // interrupts it; it never blocks the owner's admissions/read pump.
            // A stopped run waits for them too, through its own stop: the
            // user's next stop ends them, and so this wait.
            run.stopped = cancelled;
            waited = self.wait_for(host, run, &owned, None, false, true);
        }
        for name in &owned {
            host.stop_child(name);
        }
        // Only reporting handles leave here. Child owners retain real cleanup
        // and their original ledgers until their native work is idle.
        let approval = self.children(host, &names)?.approval_required || activity.approval_required;
        if let Err(error) = waited
            && error.name() == lh_core::error::Error::CANCELLED
        {
            return Err(error);
        }
        Ok(approval)
    }
    pub(crate) fn waiting(
        &self,
        host: &mut dyn crate::host::Host,
    ) -> lh_core::error::Result<Option<lh_core::conversation::Call>> {
        use lh_core::conversation::{Call, CallKind, Function, Message, Role};
        let all: Vec<_> = host.history().children.keys().cloned().collect();
        if all.is_empty() {
            return Ok(None);
        }
        let names = self.children(host, &all)?.active(&all);
        if names.is_empty() {
            return Ok(None);
        }
        let taken = |id: &str| {
            host.history()
                .messages
                .iter()
                .any(|m| m.tool_calls.iter().any(|c| c.id == id))
        };
        let id = (1..)
            .map(|n| format!("lh-wait-{n}"))
            .find(|id| !taken(id))
            .expect("finite history");
        let call = Call {
            id,
            kind: CallKind::Function,
            function: Function {
                name: "agent".into(),
                arguments: serde_json::json!({ "wait": names }).to_string(),
            },
        };
        crate::model::log(
            host,
            lh_core::record::Record::Message {
                input: None,
                message: Message {
                    content: None,
                    tool_calls: vec![call.clone()],
                    ..Message::text(Role::Assistant, String::new())
                },
            },
        )?;
        Ok(Some(call))
    }
}
