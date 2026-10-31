//! One bounded session map for socket views and in-process/headless hosts.
//! Never call an engine, a waiter, or a join while holding the map lock.
use super::{owner::Session, reaper::Reaper};
use crate::turn::{ChildStart, Spawn};
use lh_core::error::{Error, Result};
use lh_core::policy::Approval;
use lh_host::client::{Status, Stop, WATCH};
use lh_host::{
    cancel::Flag,
    clock::{Clock, Wake},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

const SESSIONS: usize = 32;
#[derive(Clone)]
pub(super) struct Parent {
    pub path: PathBuf,
    pub run: u64,
}
#[derive(Clone)]
pub(super) struct Link {
    pub parent: Option<Parent>,
    pub label: String,
    pub flag: Arc<Flag>,
}

/// Shared presentation budget, so aggregating linked descendants cannot
/// overflow a root view's bounded reply. Reservations never imply approval.
#[derive(Default)]
pub(super) struct QuestionBudget(Mutex<(usize, usize)>);
pub(super) struct Charge {
    budget: Arc<QuestionBudget>,
    bytes: usize,
}
impl QuestionBudget {
    pub fn reserve(self: &Arc<Self>, bytes: usize) -> Result<Charge> {
        let mut used = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if used.0 >= 65 || used.1 + bytes > 1024 * 1024 {
            return Err(Error::new(Error::RUNTIME_QUESTION_LIMIT));
        }
        used.0 += 1;
        used.1 += bytes;
        Ok(Charge {
            budget: self.clone(),
            bytes,
        })
    }
}
impl Drop for Charge {
    fn drop(&mut self) {
        let mut used = self.budget.0.lock().unwrap_or_else(|e| e.into_inner());
        used.0 -= 1;
        used.1 -= self.bytes;
    }
}

pub(super) struct Registry {
    entries: Mutex<BTreeMap<PathBuf, Arc<Session>>>,
    sessions: Option<PathBuf>,
    clock: Clock,
    approvals: bool,
    stopping: AtomicBool,
    settings_cursor: AtomicUsize,
    pub budget: Arc<QuestionBudget>,
    pub reaper: Arc<Reaper>,
    /// Poked by every owner change and cleanup step: the loop that
    /// maintains this registry sleeps on it until the next due moment.
    pub wake: Arc<Wake>,
    incarnation: String,
    /// Runs between this pass's snapshot and its eviction, so a test can
    /// create an owner the way a concurrent caller gives birth to one.
    #[cfg(test)]
    after_snapshot: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}
impl Registry {
    pub fn new(sessions: Option<PathBuf>, clock: Clock, approvals: bool) -> Result<Arc<Self>> {
        let wake = Wake::new()?;
        // Lifecycle cleanup must not consume the model/test clock.
        let reaper = Reaper::new(Clock::default(), Some(wake.clone()))?;
        Self::with_reaper(sessions, clock, approvals, reaper, wake)
    }
    pub fn with_reaper(
        sessions: Option<PathBuf>,
        clock: Clock,
        approvals: bool,
        reaper: Arc<Reaper>,
        wake: Arc<Wake>,
    ) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            wake,
            entries: Mutex::new(BTreeMap::new()),
            sessions,
            clock,
            approvals,
            stopping: AtomicBool::new(false),
            settings_cursor: AtomicUsize::new(0),
            budget: Arc::new(QuestionBudget::default()),
            reaper,
            // One authority per registry, and a registry is one runtime: the
            // socket server greets clients with it and a run's live file is
            // named for it, so both name the same thing.
            incarnation: lh_host::file::random()?,
            #[cfg(test)]
            after_snapshot: Mutex::new(None),
        }))
    }
    pub fn incarnation(&self) -> &str {
        &self.incarnation
    }
    pub fn session(self: &Arc<Self>, path: &Path) -> Result<Arc<Session>> {
        let path = lh_host::client::canonical(path)?;
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if self.stopping.load(Ordering::Acquire) {
            return Err(Error::new("RuntimeStopping"));
        }
        if let Some(session) = entries.get(&path) {
            return Ok(session.clone());
        }
        let identity = identity(&path);
        let directory = inode(&path);
        for (other, session) in entries.iter() {
            if identity.is_some() && identity == self::identity(other) {
                // A hard-linked log in a different directory is not a full
                // session alias: its artifacts and child paths differ. Refuse
                // it rather than admitting a second engine or a broken view.
                if inode(&path) != inode(other) {
                    return Err(Error::new("RuntimePathAlias"));
                }
                return Ok(session.clone());
            }
            // Preserve pre-creation alias safety without rejecting two
            // already distinct directories on a case-sensitive filesystem.
            if path
                .as_os_str()
                .as_bytes()
                .eq_ignore_ascii_case(other.as_os_str().as_bytes())
            {
                match (directory, inode(other)) {
                    (Some(a), Some(b)) if a != b => {}
                    (Some(_), Some(_)) => return Ok(session.clone()),
                    _ => return Err(Error::new("RuntimePathAlias")),
                }
            }
        }
        if entries.len() >= SESSIONS {
            return Err(Error::new("RuntimeSessionLimit"));
        }
        let session = Session::registered(
            path.clone(),
            self.sessions.clone(),
            self.clock.clone(),
            Arc::downgrade(self),
            self.approvals,
            self.reaper.clone(),
            self.incarnation.clone(),
            Some(self.wake.clone()),
        );
        entries.insert(path, session.clone());
        Ok(session)
    }
    pub fn snapshot(&self) -> Vec<Arc<Session>> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }
    pub fn maintain(&self) {
        let sessions = self.snapshot();
        // One synchronous settings attempt per pass, fair across idle owners.
        // Accepts and signals run again before the next authority pass.
        let settings = self.settings_cursor.fetch_add(1, Ordering::Relaxed) % sessions.len().max(1);
        for (index, session) in sessions.iter().enumerate() {
            session.maintain_settings(index == settings);
        }
        // This pass's own references end here, so from now on one strong
        // count means the map alone holds the owner.
        drop(sessions);
        #[cfg(test)]
        {
            let hook = self
                .after_snapshot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(hook) = hook {
                hook();
            }
        }
        let removed = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let idle: Vec<_> = entries
                .iter()
                .filter(|(_, session)| {
                    // Only the map holds this owner. A caller that created it
                    // and still holds it is about to start its first run, and
                    // the map alone never starts one: evicting under that
                    // caller leaves the run it admits outside the registry,
                    // where no view or parent can route to it.
                    Arc::strong_count(session) == 1
                        && !session.attached()
                        && !session.retained()
                        && session.retire()
                })
                .map(|(path, _)| path.clone())
                .collect();
            idle.into_iter()
                .filter_map(|path| entries.remove(&path))
                .collect::<Vec<_>>()
        };
        // Each removed owner has handed off its set; its destructor is cheap.
        drop(removed);
    }
    /// How long the loop may sleep before an owner's timer falls due.
    pub fn due(&self) -> Option<std::time::Duration> {
        self.snapshot()
            .iter()
            .filter_map(|session| session.next_tick())
            .min()
    }
    pub fn busy(&self) -> bool {
        self.snapshot()
            .iter()
            .any(|session| session.busy().is_some())
    }
    pub fn active(&self) -> bool {
        !self.reaper.idle() || self.snapshot().iter().any(|session| session.retained())
    }
    pub fn interrupt(&self) {
        self.stopping.store(true, Ordering::Release);
        for session in self.snapshot() {
            session.interrupt();
        }
    }
    pub fn clear(&self) {
        let entries = std::mem::take(&mut *self.entries.lock().unwrap_or_else(|e| e.into_inner()));
        drop(entries);
    }
    /// Headless hosts drain on their owning thread, not an authority loop.
    pub fn drain(&self) {
        for session in self.snapshot() {
            session.shutdown();
        }
        self.reaper.drain();
        self.clear();
    }
    #[cfg(test)]
    pub fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }
    pub fn spawn(self: &Arc<Self>, parent: Option<Parent>) -> Arc<Spawn> {
        let registry = Arc::downgrade(self);
        Arc::new(move |mut start: ChildStart| {
            let registry = registry.upgrade().ok_or(Error::new("RuntimeUnavailable"))?;
            if start.link.load(Ordering::Acquire) {
                return Err(Error::new(Error::CANCELLED));
            }
            if let Some(parent) = &parent {
                let owner = registry
                    .snapshot()
                    .into_iter()
                    .find(|session| session.path == parent.path)
                    .ok_or(Error::new("RuntimeChanged"))?;
                if !registry.accepting(&owner, parent.run) {
                    return Err(Error::new("RuntimeChanged"));
                }
            }
            start.interactive &= registry.approvals;
            let child = registry.session(&start.path)?;
            // The child's questions show in its parent's views.
            let owner = parent.as_ref().and_then(|parent| {
                (registry.snapshot().into_iter()).find(|session| session.path == parent.path)
            });
            child
                .signal
                .follow(owner.as_ref().map(|owner| &owner.signal));
            child.child(start, parent.clone())
        })
    }
    fn descendants(&self, root: &Session, run: u64) -> Vec<(Arc<Session>, String)> {
        let sessions = self.snapshot();
        let mut found = Vec::new();
        let mut frontier = vec![(
            Parent {
                path: root.path.clone(),
                run,
            },
            String::new(),
        )];
        let mut visited = BTreeSet::from([run]);
        while let Some((parent, prefix)) = frontier.pop() {
            for session in &sessions {
                let Some((link, current)) = session.link() else {
                    continue;
                };
                let Some(owner) = &link.parent else {
                    continue;
                };
                if owner.path != parent.path || owner.run != parent.run || !visited.insert(current)
                {
                    continue;
                }
                let label = if prefix.is_empty() {
                    link.label
                } else {
                    format!("{prefix}/{}", link.label)
                };
                frontier.push((
                    Parent {
                        path: session.path.clone(),
                        run: current,
                    },
                    label.clone(),
                ));
                found.push((session.clone(), label));
            }
        }
        found
    }
    /// A view's status, with every running descendant's approvals merged
    /// in, and the version it stands at.
    pub fn status(
        &self,
        session: &Session,
        client: &str,
        returned: u64,
        warnings: u64,
        claim: bool,
    ) -> Result<(u64, Status)> {
        session.view(client, returned, warnings, claim, &|run| {
            let mut questions = Vec::new();
            for (child, label) in self.descendants(session, run) {
                for mut question in child.questions() {
                    question.child = Some(label.clone());
                    questions.push(question);
                }
            }
            questions
        })
    }
    /// The status once the session's version passes `since`, `stop` says
    /// so, or [`WATCH`] passes unchanged.
    #[allow(clippy::too_many_arguments)]
    pub fn watch(
        &self,
        session: &Session,
        client: &str,
        since: u64,
        returned: u64,
        warnings: u64,
        claim: bool,
        stop: &dyn Fn() -> bool,
    ) -> Result<(u64, Status)> {
        session.signal.wait(since, WATCH, stop);
        self.status(session, client, returned, warnings, claim)
    }
    fn target(&self, session: &Arc<Session>, run: u64) -> Option<Arc<Session>> {
        let current = session.busy()?;
        if current == run {
            return Some(session.clone());
        }
        self.descendants(session, current)
            .into_iter()
            .map(|(child, _)| child)
            .find(|child| child.busy() == Some(run))
    }
    fn accepting(&self, target: &Arc<Session>, run: u64) -> bool {
        let sessions = self.snapshot();
        let mut target = target.clone();
        let mut run = run;
        let mut visited = BTreeSet::new();
        loop {
            if !visited.insert(run) || !target.accepting(run) {
                return false;
            }
            let Some((link, _)) = target.link() else {
                return true;
            };
            let Some(parent) = link.parent else {
                return true;
            };
            let Some(owner) = sessions.iter().find(|session| session.path == parent.path) else {
                return false;
            };
            target = owner.clone();
            run = parent.run;
        }
    }
    pub fn answer(&self, session: &Arc<Session>, run: u64, id: u64, approval: Approval) -> bool {
        self.target(session, run)
            .is_some_and(|target| self.accepting(&target, run) && target.answer(run, id, approval))
    }
    pub fn send_now(&self, session: &Arc<Session>, run: u64) -> bool {
        // Unlike approval/stop routing, this action belongs only to the
        // attached session, never a descendant whose run happened to match.
        if session.busy() != Some(run) {
            return false;
        }
        let linked: Vec<_> = self
            .descendants(session, run)
            .into_iter()
            .filter_map(|(child, _)| child.active_work())
            .collect();
        if !session.send_now(run) {
            return false;
        }
        for work in linked {
            work.stop();
        }
        true
    }
    pub fn stop(&self, session: &Arc<Session>, run: u64) -> Stop {
        let Some(target) = self.target(session, run) else {
            return Stop::Ended;
        };
        let linked: Vec<_> = self
            .descendants(&target, run)
            .into_iter()
            .filter_map(|(child, _)| child.active_work())
            .collect();
        let stop = target.stop(run);
        if stop != Stop::Stopped {
            return stop;
        }
        // Captured work handles cannot retarget independent idle starts.
        // Close their admission/approval gates now; maintenance stops the
        // exact engines and their accepted follow-ups without waiting here.
        for work in linked {
            work.stop();
        }
        Stop::Stopped
    }
}
impl Drop for Registry {
    fn drop(&mut self) {
        let entries = std::mem::take(
            self.entries
                .get_mut()
                .unwrap_or_else(|error| error.into_inner()),
        );
        // Even exceptional teardown keeps unfinished owners and live MCP
        // sets off the dropping thread. The existing owner cap bounds this
        // handoff; retirement still uses the worker's 32-set reservation.
        self.reaper.close(entries.into_values().collect());
    }
}
fn identity(path: &Path) -> Option<(u64, u64)> {
    inode(&path.join(lh_host::session::LOG)).or_else(|| inode(path))
}
fn inode(path: &Path) -> Option<(u64, u64)> {
    std::fs::metadata(path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_testkit::tempdir;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn aliases_before_and_after_log_creation_keep_one_session_owner() {
        let tmp = tempdir();
        let registry = Registry::new(None, Clock::test(None), true).unwrap();
        let path = tmp.path().join("session");
        let owner = registry.session(&path).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("conversation.jsonl"), b"").unwrap();
        assert!(Arc::ptr_eq(&owner, &registry.session(&path).unwrap()));

        let alias = tmp.path().join("symlink");
        symlink(&path, &alias).unwrap();
        assert!(Arc::ptr_eq(&owner, &registry.session(&alias).unwrap()));

        // A hard-linked log alone does not alias artifacts or child paths.
        let hardlink = tmp.path().join("hardlink");
        fs::create_dir(&hardlink).unwrap();
        fs::hard_link(
            path.join("conversation.jsonl"),
            hardlink.join("conversation.jsonl"),
        )
        .unwrap();
        assert_eq!(
            registry.session(&hardlink).err().unwrap().name(),
            "RuntimePathAlias"
        );
        assert_eq!(registry.snapshot().len(), 1);
    }

    #[test]
    fn differently_cased_future_paths_are_refused_without_a_second_owner() {
        let tmp = tempdir();
        let registry = Registry::new(None, Clock::test(None), true).unwrap();
        let owner = registry.session(&tmp.path().join("Child")).unwrap();
        let refused = registry.session(&tmp.path().join("child")).err().unwrap();
        assert_eq!(refused.name(), "RuntimePathAlias");
        assert!(Arc::ptr_eq(
            &owner,
            &registry.session(&tmp.path().join("Child")).unwrap()
        ));
        assert_eq!(registry.snapshot().len(), 1);
    }

    #[test]
    fn existing_ascii_case_paths_follow_directory_inodes_not_name_folding() {
        let tmp = tempdir();
        let upper = tmp.path().join("Child");
        let lower = tmp.path().join("child");
        fs::create_dir(&upper).unwrap();
        match fs::create_dir(&lower) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => panic!("cannot create case fixture: {error}"),
        }
        let registry = Registry::new(None, Clock::test(None), true).unwrap();
        let first = registry.session(&upper).unwrap();
        let second = registry.session(&lower).unwrap();
        if inode(&upper) == inode(&lower) {
            assert!(Arc::ptr_eq(&first, &second));
            assert_eq!(registry.snapshot().len(), 1);
        } else {
            assert!(!Arc::ptr_eq(&first, &second));
            assert_eq!(registry.snapshot().len(), 2);
        }
    }
    #[test]
    fn maintenance_cannot_evict_a_session_between_lookup_and_admission() {
        let tmp = tempdir();
        let registry = Registry::new(None, Clock::test(None), true).unwrap();
        let path = tmp.path().join("session");
        let owner = registry.session(&path).unwrap();
        let weak = Arc::downgrade(&owner);
        registry.maintain();
        assert!(Arc::ptr_eq(&owner, &registry.session(&path).unwrap()));
        drop(owner);
        registry.maintain();
        assert!(weak.upgrade().is_none());
        assert!(registry.snapshot().is_empty());
    }

    #[test]
    fn maintenance_keeps_an_owner_a_concurrent_caller_created_and_still_holds() {
        let tmp = tempdir();
        let registry = Registry::new(None, Clock::test(None), true).unwrap();
        let path = tmp.path().join("started");
        let held: Arc<Mutex<Option<Arc<Session>>>> = Arc::new(Mutex::new(None));
        let (created, start) = (held.clone(), registry.clone());
        *registry
            .after_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move || {
            *created.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(start.session(&path).unwrap());
        }));
        registry.maintain();
        let owner = held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(Arc::downgrade)
            .expect("a caller mid-start keeps its owner registered");
        assert_eq!(registry.snapshot().len(), 1);
        assert!(owner.upgrade().is_some());
        held.lock().unwrap_or_else(|e| e.into_inner()).take();
        registry.maintain();
        assert!(
            owner.upgrade().is_none(),
            "an owner nobody holds is released on the next pass"
        );
        assert!(registry.snapshot().is_empty());
    }

    #[test]
    fn blocked_cleanup_keeps_full_idle_registry_resident_without_extra_owners() {
        let tmp = tempdir();
        let wake = Wake::new().unwrap();
        let reaper = Reaper::new(Clock::test(None), Some(wake.clone())).unwrap();
        let registry =
            Registry::with_reaper(None, Clock::test(None), true, reaper.clone(), wake).unwrap();
        let (entered, release) = reaper.pause();
        reaper
            .try_retire(&Arc::new(lh_host::mcp::Servers::new(Clock::test(None))))
            .unwrap();
        entered.recv_timeout(lh_testkit::HANG).unwrap();
        for _ in 1..32 {
            reaper
                .try_retire(&Arc::new(lh_host::mcp::Servers::new(Clock::test(None))))
                .unwrap();
        }
        for index in 0..SESSIONS {
            drop(
                registry
                    .session(&tmp.path().join(format!("s-{index}")))
                    .unwrap(),
            );
        }
        registry.maintain(); // must return while the cleanup worker is blocked
        assert_eq!(registry.snapshot().len(), SESSIONS);
        assert_eq!(
            registry
                .session(&tmp.path().join("extra"))
                .err()
                .unwrap()
                .name(),
            "RuntimeSessionLimit"
        );
        assert!(registry.active());
        release.send(()).unwrap();
        reaper.drain();
        registry.maintain();
        assert!(registry.snapshot().is_empty());
        reaper.drain();
        assert!(!registry.active());
    }

    #[test]
    fn registry_drop_hands_unretired_owners_to_the_same_blocked_worker() {
        let tmp = tempdir();
        let wake = Wake::new().unwrap();
        let reaper = Reaper::new(Clock::test(None), Some(wake.clone())).unwrap();
        let registry =
            Registry::with_reaper(None, Clock::test(None), true, reaper.clone(), wake).unwrap();
        let session = registry.session(&tmp.path().join("idle")).unwrap();
        let weak = Arc::downgrade(&session);
        drop(session);
        let (entered, release) = reaper.pause();
        reaper
            .try_retire(&Arc::new(lh_host::mcp::Servers::new(Clock::test(None))))
            .unwrap();
        entered.recv_timeout(lh_testkit::HANG).unwrap();
        let (done, returned) = std::sync::mpsc::sync_channel(1);
        let dropping = std::thread::spawn(move || {
            drop(registry);
            done.send(()).unwrap();
        });
        returned.recv_timeout(lh_testkit::HANG).unwrap();
        dropping.join().unwrap();
        assert!(
            weak.upgrade().is_some(),
            "final owners stay owned by cleanup, not the dropping thread"
        );
        assert!(!reaper.idle());
        release.send(()).unwrap();
        reaper.drain();
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn shared_question_budget_refuses_whole_and_reclaims_both_limits() {
        let budget = Arc::new(QuestionBudget::default());
        let mut charges = Vec::new();
        for _ in 0..65 {
            charges.push(budget.reserve(1).unwrap());
        }
        assert_eq!(
            budget.reserve(1).err().unwrap().name(),
            "RuntimeQuestionLimit"
        );
        assert_eq!(*budget.0.lock().unwrap(), (65, 65));
        drop(charges.pop());
        charges.push(budget.reserve(1).unwrap());
        drop(charges);
        assert_eq!(*budget.0.lock().unwrap(), (0, 0));
        let full = budget.reserve(1024 * 1024).unwrap();
        assert_eq!(
            budget.reserve(1).err().unwrap().name(),
            "RuntimeQuestionLimit"
        );
        assert_eq!(*budget.0.lock().unwrap(), (1, 1024 * 1024));
        drop(full);
        assert_eq!(*budget.0.lock().unwrap(), (0, 0));
    }
}
