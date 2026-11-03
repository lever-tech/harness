//! This owner reconciles two journals while idle. The engine proposes only
//! evidence-backed records; the owner does bounded child reads and its own checked sync.
use super::{NativeHost, Session, lock};
use lh_core::{
    error::{Error, Result},
    projection::{Read, Reply},
};
use lh_host::{cancel::Flag, session::journal::Fence};
use std::collections::BTreeSet;

impl Session {
    /// The read waits on the existing signal and serves only local evidence meanwhile, so
    /// a read already reconciling a descendant neither blocks a parent's independent
    /// evidence query nor recurses into more reads.
    fn delegated_from(
        &self,
        host: &mut NativeHost,
        child: &Session,
        dispatch: lh_core::record::Dispatch,
    ) -> Result<Reply> {
        let clock = lh_host::clock::Clock::default();
        let until = clock.now() + lh_host::client::WAIT;
        let receive =
            child.enqueue_read(Read::Delegated { dispatch }, Some(self.signal.clone()))?;
        loop {
            let version = self.signal.engine_version();
            self.service_delegated(host);
            match receive.try_recv() {
                Ok(result) => return result,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return Err(Error::new("RuntimeEngineFailed"));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
            let left = until.saturating_duration_since(clock.now());
            if left.is_zero() {
                return Err(Error::new("RuntimeReadTimeout"));
            }
            self.signal.wait_engine(version, left);
        }
    }
    pub(super) fn reconcile_children(&self, host: &mut NativeHost) -> Result<()> {
        let Some(registry) = self.registry.upgrade() else {
            // The isolated read fixtures have no runtime or child authority.
            return Ok(());
        };
        let flag = Flag::new(false);
        let captured = (|| {
            let writer = match host.writer(&self.path, &flag) {
                Ok(writer) => writer,
                Err(error) if error.name() == Error::FILE_NOT_FOUND => return Ok(None),
                Err(error) => return Err(error),
            };
            let history = &writer.history;
            let queries: Vec<_> = history
                .unresolved_children()
                .filter(|(name, _, dispatch)| history.dispatches.get(*name) != Some(*dispatch))
                .map(|(name, _, dispatch)| (name.to_owned(), dispatch.clone()))
                .collect();
            Ok(Some((
                [history.epoch, history.revision],
                writer.bytes(),
                queries,
            )))
        })();
        // No borrowed writer and no runtime lock spans a child read.
        host.release();
        let Some((revision, end, queries)) = captured? else {
            return Ok(());
        };
        if queries.is_empty() {
            return Ok(());
        }
        let mut delegated = BTreeSet::new();
        for (name, dispatch) in queries {
            let path = self.path.join("agents").join(name);
            let child = registry.session(&path)?;
            match self.delegated_from(host, &child, dispatch.clone()) {
                Ok(Reply::Delegated(true)) => {
                    delegated.insert(dispatch);
                }
                Ok(Reply::Delegated(false)) => {}
                Ok(_) => return Err(Error::new("ProjectionReply")),
                Err(error) if error.name() == Error::FILE_NOT_FOUND => {}
                Err(error) => return Err(error),
            }
        }
        if delegated.is_empty() {
            return Ok(());
        }
        let result = (|| {
            let mut writer = host.writer(&self.path, &flag)?;
            if [writer.history.epoch, writer.history.revision] != revision || writer.bytes() != end
            {
                return Err(Error::new("SessionChanged"));
            }
            let repairs = lh_engine::child_repairs(writer.history, &delegated);
            if !repairs.is_empty() {
                for record in repairs {
                    writer.append(record)?;
                }
                writer.journal.fence(Fence::Recovery)?;
            }
            Ok(())
        })();
        if host.release() {
            lock(&self.state).log_failed = true;
            self.signal.bump();
        }
        result
    }
}

use super::*;
impl Session {
    pub(crate) fn active_child(self: &Arc<Self>) -> Option<(Arc<Self>, u64)> {
        let state = lock(&self.state);
        state
            .child
            .as_ref()
            .filter(|child| child.result.is_none())
            .map(|child| (self.clone(), child.interval))
    }
    pub(crate) fn child_outcome(&self, interval: u64) -> Option<Result<Outcome>> {
        let state = lock(&self.state);
        match state
            .child
            .as_ref()
            .filter(|child| child.interval == interval)
        {
            Some(child) => child.result.clone(),
            None => Some(Err(Error::new("ChildIntervalChanged"))),
        }
    }
    pub(crate) fn child_running(&self, interval: u64) -> bool {
        self.child_outcome(interval).is_none()
    }
    #[cfg(test)]
    pub(crate) fn child_stopped(&self, interval: u64) -> bool {
        lock(&self.state)
            .child
            .as_ref()
            .is_some_and(|child| child.interval == interval && child.stopping)
    }
    pub(crate) fn stop_child_interval(&self, interval: u64) {
        let changed = {
            let mut state = lock(&self.state);
            state
                .child
                .as_mut()
                .filter(|child| child.interval == interval && child.result.is_none())
                .is_some_and(|child| !std::mem::replace(&mut child.stopping, true))
        };
        if changed {
            self.signal.bump();
        }
    }
    pub(crate) fn child_parent_end(&self, interval: u64) -> Option<u64> {
        lock(&self.state)
            .child
            .as_ref()
            .filter(|child| child.interval == interval)
            .and_then(|child| child.delivered)
    }
    pub(super) fn wait_child_admitted(&self, interval: u64) -> Result<()> {
        loop {
            let version = self.signal.engine_version();
            {
                let state = lock(&self.state);
                let child = state
                    .child
                    .as_ref()
                    .filter(|child| child.interval == interval)
                    .ok_or(Error::new("ChildIntervalChanged"))?;
                if child.admitted.is_some() {
                    return Ok(());
                }
                if let Some(result) = &child.result {
                    return Err(result
                        .as_ref()
                        .err()
                        .cloned()
                        .unwrap_or(Error::new("ChildNotAccepted")));
                }
            }
            self.signal.wait_change(version);
        }
    }
    #[cfg(test)]
    pub(crate) fn fixture_child(self: &Arc<Self>) -> (Arc<Self>, u64) {
        let interval = next_run().unwrap();
        lock(&self.state).child = Some(ChildProgress::new(interval));
        (self.clone(), interval)
    }
    #[cfg(test)]
    pub(crate) fn finish_child(&self, interval: u64, result: Result<Outcome>) {
        lock(&self.state).finish_child(interval, result);
        self.signal.bump();
    }
    pub(crate) fn questions(&self) -> Vec<Question> {
        lock(&self.state)
            .questions
            .values()
            .map(|pending| pending.question.clone())
            .collect()
    }
    pub(crate) fn child(
        self: &Arc<Self>,
        start: ChildStart,
        parent: Option<Parent>,
    ) -> Result<(Arc<Self>, u64)> {
        lh_host::client::valid_task(&start.task)?;
        start.cfg.validate()?;
        if !lh_core::text::valid_label(&start.label) {
            return Err(Error::new("InvalidSettings"));
        }
        // The key is allocated before any owner lock is taken or child ownership published.
        let key = {
            #[cfg(test)]
            if let Some(error) = lock(&self.child_key_error).take() {
                return Err(error);
            }
            lh_host::client::admission_key()?
        };
        let fence = self.fence()?;
        let mut machine = lock(&self.machine);
        let mut state = lock(&self.state);
        if state.shutting_down || start.link.load(Ordering::Acquire) {
            return Err(Error::new("RuntimeStopping"));
        }
        if state.busy.is_some() {
            return Err(Error::new("SessionBusy"));
        }
        let run = next_run()?;
        state.child = Some(ChildProgress::new(run));
        let link = Link {
            parent,
            label: start.label,
            flag: start.link,
        };
        state.link = Some(link.clone());
        state.pinned = true;
        drop(state);
        let previous = machine.pin.replace(Pin {
            interval: run,
            link,
            on_end: start.on_end,
        });
        let initial = matches!(&start.task, Task::Prompt(_)).then_some(key);
        let prompt = matches!(&start.task, Task::Prompt(_));
        if let Err(error) = self.begin(
            &mut machine,
            start.cfg,
            start.task,
            None,
            initial,
            run,
            None,
            start.interactive,
            Some(start.origin),
            fence,
        ) {
            machine.pin = previous;
            let mut state = lock(&self.state);
            state.link = None;
            state.child = None;
            state.pinned = machine.pin.is_some();
            return Err(error);
        }
        drop(machine);
        // Parent publication follows the child's Accepted/Started sync, not a separate RAM
        // promise. This wait runs on the parent's effect worker.
        if prompt {
            self.wait_child_admitted(run)?;
        }
        Ok((self.clone(), run))
    }
}
