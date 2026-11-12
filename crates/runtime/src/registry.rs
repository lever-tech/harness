//! One bounded session map for socket views and in-process or headless hosts. Nothing
//! calls an engine, waits or joins while it holds the map lock.
use super::{
    owner::{Session, Signal},
    reaper::Reaper,
};
use crate::children::ChildStart;
use lh_core::error::{Error, Result};
use lh_core::lock;
use lh_core::policy::Approval;
use lh_core::projection::Answer;
use lh_core::{
    conversation::Message,
    projection::{Read, Reply},
};
use lh_host::client::{Status, Stop};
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
    pub(crate) path: PathBuf,
    pub(crate) run: u64,
}
#[derive(Clone)]
pub(super) struct Link {
    pub(crate) parent: Option<Parent>,
    pub(crate) label: String,
    pub(crate) flag: Arc<Flag>,
}

/// A shared presentation budget, so aggregating linked descendants cannot overflow a
/// root view's bounded reply. A reservation never implies approval.
#[derive(Default)]
pub(super) struct QuestionBudget(Mutex<(usize, usize)>);
pub(super) struct Charge {
    budget: Arc<QuestionBudget>,
    bytes: usize,
}
impl QuestionBudget {
    pub(crate) fn reserve(self: &Arc<Self>, bytes: usize) -> Result<Charge> {
        let mut used = lock(&self.0);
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
        let mut used = lock(&self.budget.0);
        used.0 -= 1;
        used.1 -= self.bytes;
    }
}

#[cfg(test)]
type StartChild = Box<dyn Fn(ChildStart) -> Result<(Arc<Session>, u64)> + Send>;

pub(super) struct Registry {
    entries: Mutex<BTreeMap<PathBuf, Arc<Session>>>,
    /// Owner appearance and eviction change how a child's Busy is observed, so a watch
    /// subscribes before its lookup, without creating historical owners.
    pub(crate) changes: Arc<Signal>,
    sessions: Option<PathBuf>,
    clock: Clock,
    approvals: bool,
    stopping: AtomicBool,
    settings_cursor: AtomicUsize,
    pub(crate) budget: Arc<QuestionBudget>,
    pub(crate) reaper: Arc<Reaper>,
    /// Every owner change and cleanup step pokes it; the registry's maintenance loop sleeps
    /// on it until the next due moment.
    pub(crate) wake: Arc<Wake>,
    incarnation: String,
    /// Runs between this pass's snapshot and its eviction, so a test can create an owner the
    /// way a concurrent caller does.
    #[cfg(test)]
    after_snapshot: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs between selecting a last reply and reading its message fragments.
    #[cfg(test)]
    before_message: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    pub(crate) start_child: Mutex<Option<StartChild>>,
}
impl Registry {
    pub(crate) fn new(
        sessions: Option<PathBuf>,
        clock: Clock,
        approvals: bool,
    ) -> Result<Arc<Self>> {
        let wake = Wake::new()?;
        // Lifecycle cleanup must not consume the model or test clock.
        let reaper = Reaper::new(Clock::default(), Some(wake.clone()))?;
        Self::with_reaper(sessions, clock, approvals, reaper, wake)
    }
    pub(crate) fn with_reaper(
        sessions: Option<PathBuf>,
        clock: Clock,
        approvals: bool,
        reaper: Arc<Reaper>,
        wake: Arc<Wake>,
    ) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            wake,
            entries: Mutex::new(BTreeMap::new()),
            changes: Signal::new(None),
            sessions,
            clock,
            approvals,
            stopping: AtomicBool::new(false),
            settings_cursor: AtomicUsize::new(0),
            budget: Arc::new(QuestionBudget::default()),
            reaper,
            // One authority per registry, and a registry is one runtime: the socket server greets
            // clients with this incarnation.
            incarnation: lh_host::file::random()?,
            #[cfg(test)]
            after_snapshot: Mutex::new(None),
            #[cfg(test)]
            before_message: Mutex::new(None),
            #[cfg(test)]
            start_child: Mutex::new(None),
        }))
    }
    pub(crate) fn incarnation(&self) -> &str {
        &self.incarnation
    }
    pub(crate) fn session(self: &Arc<Self>, path: &Path) -> Result<Arc<Session>> {
        let path = lh_host::client::canonical(path)?;
        let mut entries = lock(&self.entries);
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
                // A hard-linked log in a different directory is not a full session alias: its
                // artifacts and child paths differ. Refuse it rather than admitting a second engine
                // or a broken view.
                if inode(&path) != inode(other) {
                    return Err(Error::new("RuntimePathAlias"));
                }
                return Ok(session.clone());
            }
            // This keeps alias safety before a log exists, without rejecting two already distinct
            // directories on a case-sensitive filesystem.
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
        drop(entries);
        self.changes.bump();
        Ok(session)
    }
    pub(crate) fn child_facts(
        &self,
        parent: &Session,
        names: &[String],
    ) -> Result<lh_core::projection::Reply> {
        if names.is_empty()
            || names.len() > 16
            || names
                .iter()
                .any(|name| !lh_core::conversation::child_named(name))
        {
            return Err(Error::new("InvalidChildPath"));
        }
        let mut path = parent.path.clone();
        for name in names {
            path = path.join("agents").join(name);
        }
        let path = lh_host::client::canonical(&path)?;
        // Resident-only: the transport must not validate historical children while it
        // materializes another view's seed. No map lock is held while the existing owner
        // services this bounded request.
        let child = lock(&self.entries)
            .get(&path)
            .cloned()
            .ok_or(Error::new("ProjectionUnavailable"))?;
        child.read(lh_core::projection::Read::Facts)
    }
    /// A resident lookup only: a passive control must not create or reopen an owner.
    pub(crate) fn resident(&self, path: &Path) -> Result<Arc<Session>> {
        lock(&self.entries)
            .get(path)
            .cloned()
            .ok_or(Error::new(Error::UNKNOWN_SESSION))
    }
    pub(crate) fn snapshot(&self) -> Vec<Arc<Session>> {
        lock(&self.entries).values().cloned().collect()
    }
    pub(crate) fn maintain(&self) {
        let sessions = self.snapshot();
        // One synchronous settings attempt per pass, fair across idle owners, and accepts and
        // signals run again before the next authority pass.
        let settings = self.settings_cursor.fetch_add(1, Ordering::Relaxed) % sessions.len().max(1);
        for (index, session) in sessions.iter().enumerate() {
            session.maintain_settings(index == settings);
        }
        // This pass's own references end here, so from now on a strong count of one means the
        // map alone holds the owner.
        drop(sessions);
        #[cfg(test)]
        {
            let hook = lock(&self.after_snapshot).take();
            if let Some(hook) = hook {
                hook();
            }
        }
        let removed = {
            let mut entries = lock(&self.entries);
            let idle: Vec<_> = entries
                .iter()
                .filter(|(_, session)| {
                    // Only the map holds this owner. A caller that created it and still holds it is
                    // about to start its first run, and the map alone never starts one: evicting
                    // under that caller would leave the run it admits outside the registry, where
                    // no view or parent can route to it.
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
        // Each removed owner has handed off its server set, so its destructor is cheap.
        let changed = !removed.is_empty();
        drop(removed);
        if changed {
            self.changes.bump();
        }
    }
    /// How long the loop may sleep before an owner's timer falls due.
    pub(crate) fn due(&self) -> Option<std::time::Duration> {
        self.snapshot()
            .iter()
            .filter_map(|session| session.next_tick())
            .min()
    }
    pub(crate) fn busy(&self) -> bool {
        self.snapshot()
            .iter()
            .any(|session| session.busy().is_some())
    }
    pub(crate) fn active(&self) -> bool {
        !self.reaper.idle() || self.snapshot().iter().any(|session| session.retained())
    }
    pub(crate) fn interrupt(&self) {
        self.stopping.store(true, Ordering::Release);
        for session in self.snapshot() {
            session.interrupt();
        }
    }
    pub(crate) fn clear(&self) {
        let entries = std::mem::take(&mut *lock(&self.entries));
        let changed = !entries.is_empty();
        drop(entries);
        if changed {
            self.changes.bump();
        }
    }
    /// Headless hosts drain on their owning thread, not an authority loop.
    pub(crate) fn drain(&self) {
        for session in self.snapshot() {
            session.shutdown();
        }
        self.reaper.drain();
        self.clear();
    }
    #[cfg(test)]
    pub(crate) fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }
    /// Reads another owner's bounded projection. Activity never creates an owner.
    pub(crate) fn read(self: &Arc<Self>, path: &Path, request: Read) -> Result<Reply> {
        if matches!(request, Read::Busy) {
            let path = lh_host::client::canonical(path)?;
            let owner = lock(&self.entries).get(&path).cloned();
            return Ok(Reply::Busy(owner.map_or_else(
                || lh_host::session::locked(&path),
                |owner| {
                    owner.busy().is_some()
                        || (!owner.owns_writer() && lh_host::session::locked(&path))
                },
            )));
        }
        self.session(path)?.read(request)
    }
    /// A session's facts. A never-created reservation is not a session.
    pub(crate) fn facts(self: &Arc<Self>, path: &Path) -> Result<lh_core::projection::Facts> {
        match self.read(path, lh_core::projection::Read::Facts)? {
            lh_core::projection::Reply::Facts(facts) if facts.header.is_none() => {
                Err(Error::new(Error::FILE_NOT_FOUND))
            }
            lh_core::projection::Reply::Facts(facts) => Ok(*facts),
            _ => Err(Error::new("ProjectionReply")),
        }
    }
    pub(crate) fn message(
        self: &Arc<Self>,
        path: &Path,
        revision: [u64; 2],
        index: u64,
    ) -> Answer<Message> {
        #[cfg(test)]
        if let Some(hook) = lock(&self.before_message).take() {
            hook();
        }
        let mut assembly = lh_core::projection::Assembly::default();
        let mut offset = 0;
        loop {
            let request = lh_core::projection::Read::Message {
                revision,
                index,
                offset,
            };
            let part = match self.read(path, request) {
                Ok(lh_core::projection::Reply::Fragment(part)) => part,
                Ok(lh_core::projection::Reply::Stale(head)) => return Answer::Stale(head),
                Ok(_) => return Answer::Fatal(Error::new("ProjectionReply")),
                Err(error) => return Answer::Fatal(error),
            };
            if (part.revision, part.index, part.offset) != (revision, index, offset) {
                return Answer::Fatal(Error::new("ProjectionFragment"));
            }
            let next = part.next;
            let value = match assembly.push(part) {
                Ok(value) => value,
                Err(error) => return Answer::Fatal(error),
            };
            if let Some(message) = value {
                return Answer::Done(message);
            }
            let Some(next) = next else {
                return Answer::Fatal(Error::new("ProjectionFragment"));
            };
            offset = next;
        }
    }
    /// An idle session's last answer. An owner that reloads (a fresh epoch) or edits
    /// between the facts and this read changes the revision, so read both again rather than
    /// fail the caller.
    pub(crate) fn last_reply(
        self: &Arc<Self>,
        path: &Path,
        mut facts: lh_core::projection::Facts,
    ) -> Result<Option<Message>> {
        // Keep one owner across retries and every fragment. Otherwise maintenance can
        // retire it after each read, so even freshly read facts name an obsolete epoch.
        let _owner = self.session(path)?;
        for _ in 0..3 {
            let Some(index) = facts.last_assistant else {
                return Ok(None);
            };
            match self.message(path, facts.revision, index) {
                // The owner's window moved between the facts and this read:
                // read both again, which this auxiliary may do three times.
                Answer::Stale(_) => facts = self.facts(path)?,
                Answer::Fatal(error) => return Err(error),
                Answer::Done(message) => return Ok(Some(message)),
            }
        }
        // Three windows in a row moved under one read: the session is being
        // edited without pause, and there is no last reply to name.
        Err(Error::new("ProjectionUnavailable"))
    }
    pub(crate) fn start(
        self: &Arc<Self>,
        mut start: ChildStart,
        parent: Option<Parent>,
    ) -> Result<(Arc<Session>, u64)> {
        #[cfg(test)]
        if let Some(starting) = lock(&self.start_child).as_ref() {
            return starting(start);
        }
        if start.link.load(Ordering::Acquire) {
            return Err(Error::new(Error::CANCELLED));
        }
        let owner = if let Some(parent) = &parent {
            let owner = self
                .snapshot()
                .into_iter()
                .find(|session| session.path == parent.path)
                .ok_or(Error::new("RuntimeChanged"))?;
            if !self.accepting(&owner, parent.run) {
                return Err(Error::new("RuntimeChanged"));
            }
            Some(owner)
        } else {
            None
        };
        start.interactive &= self.approvals;
        let child = self.session(&start.path)?;
        child
            .signal
            .follow(owner.as_ref().map(|owner| &owner.signal));
        child.child(start, parent)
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
    /// A view's status, with every running descendant's approvals merged in, and the version
    /// the view stands at.
    pub(crate) fn status(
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
            // The target itself takes work, and its ancestors need only parent it.
            let live = match visited.is_empty() {
                true => target.accepting(run),
                false => target.parenting(run),
            };
            if !visited.insert(run) || !live {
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
    pub(crate) fn answer(
        &self,
        session: &Arc<Session>,
        run: u64,
        id: u64,
        approval: Approval,
    ) -> bool {
        self.target(session, run)
            .is_some_and(|target| self.accepting(&target, run) && target.answer(run, id, approval))
    }
    pub(crate) fn send_now(&self, session: &Arc<Session>, run: u64) -> bool {
        // Unlike approval and stop routing, this action belongs only to the attached session,
        // never to a descendant whose run happened to match.
        if session.busy() != Some(run) {
            return false;
        }
        let linked: Vec<_> = self
            .descendants(session, run)
            .into_iter()
            .filter_map(|(child, _)| child.active_child())
            .collect();
        if !session.send_now(run) {
            return false;
        }
        for work in linked {
            work.0.stop_child_interval(work.1);
        }
        true
    }
    /// A user's cancel. The first stops the run's own work while its running children go on,
    /// and says how many; the run ends when they do. Another still-stopping cancel stops them
    /// too.
    pub(crate) fn stop(&self, session: &Arc<Session>, run: u64) -> Stop {
        self.stop_run(session, run, false)
    }
    /// Stops the run and its children at once: teardown, not a user's cancel.
    pub(crate) fn halt(&self, session: &Arc<Session>, run: u64) {
        self.stop_run(session, run, true);
    }
    fn stop_run(&self, session: &Arc<Session>, run: u64, children: bool) -> Stop {
        let Some(target) = self.target(session, run) else {
            return Stop::Ended;
        };
        let linked: Vec<_> = self
            .descendants(&target, run)
            .into_iter()
            .filter_map(|(child, _)| {
                let parent = child.link().and_then(|(link, _)| link.parent);
                let direct = parent.is_some_and(|p| p.path == target.path && p.run == run);
                Some((child.active_child()?, direct))
            })
            .collect();
        let stop = target.stop(run);
        if stop == Stop::Ended || !(children || stop == Stop::AlreadyStopping) {
            let running = linked.iter().filter(|(_, direct)| *direct).count() as u64;
            return match stop {
                Stop::Stopped if running > 0 => Stop::Waiting { children: running },
                stop => stop,
            };
        }
        // Captured work handles cannot retarget an independent idle start, so this closes their
        // admission and approval gates now; maintenance stops the exact engines and their accepted
        // follow-ups without waiting here.
        for (work, _) in linked {
            work.0.stop_child_interval(work.1);
        }
        stop
    }
}
impl Drop for Registry {
    fn drop(&mut self) {
        let entries = std::mem::take(
            self.entries
                .get_mut()
                .unwrap_or_else(|error| error.into_inner()),
        );
        // Even an exceptional teardown keeps unfinished owners and live MCP sets off the
        // dropping thread. The owner cap bounds this handoff, and retirement still uses the
        // worker's 32-set reservation.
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

    const FRAME: &str = "{\"type\":\"frame\",\"endpoint\":\"http://127.0.0.1:1/model\",\"wire\":\"chat_completions\",\"model\":\"literal\",\"instructions\":\"rules\",\"tools\":[],\"effort\":null,\"max_tokens\":null,\"extra_body\":null,\"cache_ttl\":null}\n";
    fn logged(path: &Path, rest: &str) {
        fs::create_dir(path).unwrap();
        fs::write(path.join(lh_host::session::LOG), format!("{}\n{FRAME}{rest}",
            serde_json::json!({"type":"session","version":lh_host::session::VERSION,"shell":["/bin/sh","-c"],"created_ms":0}))).unwrap();
    }
    fn registry() -> Arc<Registry> {
        Registry::new(None, Clock::test(None), true).unwrap()
    }
    fn reaped() -> (Arc<Registry>, Arc<Reaper>) {
        let wake = Wake::new().unwrap();
        let reaper = Reaper::new(Clock::test(None), Some(wake.clone())).unwrap();
        let registry = Registry::with_reaper(None, Clock::test(None), true, reaper.clone(), wake);
        (registry.unwrap(), reaper)
    }
    fn blocked(reaper: &Reaper) -> std::sync::mpsc::SyncSender<()> {
        let (entered, release) = reaper.pause();
        retire(reaper);
        entered.recv_timeout(lh_testkit::HANG).unwrap();
        release
    }
    fn retire(reaper: &Reaper) {
        reaper
            .try_retire(&Arc::new(lh_host::mcp::Servers::new(Clock::test(None))))
            .unwrap();
    }

    #[test]
    fn a_last_reply_read_against_a_superseded_revision_reads_the_facts_again() {
        let tmp = tempdir();
        let path = tmp.path().join("child");
        logged(
            &path,
            concat!(
                "{\"type\":\"started\",\"at_ms\":1}\n",
                "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"ask\"}}\n",
                "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":\"answer\"}}\n",
                "{\"type\":\"done\",\"outcome\":\"completed\",\"error\":null,\"total_ms\":1,\"ended_unix_ms\":0,\"by_phase\":{\"queued\":1}}\n",
            ),
        );
        let registry = registry();
        // This is what a reload between the two reads leaves the caller holding.
        let mut stale = registry.facts(&path).unwrap();
        stale.revision[0] += 1;
        let index = stale.last_assistant.unwrap();
        let stale_read = registry.message(&path, stale.revision, index);
        assert!(matches!(stale_read, Answer::Stale(_)), "{stale_read:?}");
        let reply = registry.last_reply(&path, stale).unwrap().unwrap();
        assert_eq!(reply.content.as_deref(), Some("answer"));
    }
    #[test]
    fn last_reply_keeps_a_reopened_owner_resident_through_retries_and_fragments() {
        let tmp = tempdir();
        let path = tmp.path().join("child");
        let answer = "answer ".repeat(lh_core::projection::FRAGMENT_BYTES / 2);
        let message = serde_json::json!({
            "type": "message",
            "message": {"role": "assistant", "content": answer},
        });
        logged(
            &path,
            &format!(
                "{{\"type\":\"started\",\"at_ms\":1}}\n\
                 {{\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":\"ask\"}}}}\n\
                 {message}\n\
                 {{\"type\":\"done\",\"outcome\":\"completed\",\"error\":null,\"total_ms\":1,\"ended_unix_ms\":0,\"by_phase\":{{\"queued\":1}}}}\n"
            ),
        );
        let previous = registry();
        let facts = previous.facts(&path).unwrap();
        previous.drain();

        let registry = registry();
        // A cold owner has no resident thread whose temporary reference could mask an
        // unpinned lookup. Its first load will also invalidate the old facts naturally.
        let owner = Arc::downgrade(&registry.session(&path).unwrap());
        let (maintaining, held) = (Arc::downgrade(&registry), owner.clone());
        *lock(&registry.before_message) = Some(Box::new(move || {
            let registry = maintaining.upgrade().unwrap();
            registry.maintain();
            assert!(
                held.upgrade().is_some(),
                "maintenance must not evict the owner of an in-progress last reply"
            );
        }));
        let reply = registry.last_reply(&path, facts.clone()).unwrap().unwrap();
        assert_eq!(reply.content.as_deref(), Some(answer.as_str()));
        let now = registry.facts(&path).unwrap();
        assert_ne!(now.revision, facts.revision, "the stale facts were retried");
        assert!(owner.upgrade().is_some());
        registry.drain();
    }
    #[test]
    fn lifetime_locks_are_not_activity_and_probes_never_allocate_historical_owners() {
        let tmp = tempdir();
        let path = tmp.path().join("idle");
        logged(&path, "");
        let registry = registry();
        let owner = registry.session(&path).unwrap();
        owner.read(Read::Facts).unwrap();
        let reopened = lh_host::session::Session::existing(&path).err().unwrap();
        assert_eq!(reopened.name(), "SessionBusy");
        let busy = |path: &Path| match registry.read(path, Read::Busy).unwrap() {
            Reply::Busy(busy) => busy,
            _ => panic!("busy"),
        };
        assert!(!busy(&path));
        for index in 0..128 {
            assert!(!busy(&tmp.path().join(format!("historical-{index}"))));
        }
        assert_eq!(registry.snapshot().len(), 1);
        let foreign = tmp.path().join("foreign");
        let writer = lh_host::session::Session::open(&foreign).unwrap().0;
        assert!(busy(&foreign));
        let reservation = registry.session(&foreign).unwrap();
        assert!(
            busy(&foreign),
            "an unvalidated reservation must not hide a foreign writer"
        );
        drop(writer);
        assert!(!busy(&foreign));
        assert_eq!(registry.snapshot().len(), 2);
        drop((reservation, owner));
        let retired = lh_testkit::until(|| {
            registry.maintain();
            registry.snapshot().is_empty()
        });
        assert!(retired, "retirement must finish without an attached view");
        let log = fs::File::open(path.join(lh_host::session::LOG)).unwrap();
        let raced = "map eviction must not race a still-locked resident descriptor";
        assert!(lh_host::file::lock(&log).unwrap(), "{raced}");
        lh_host::file::unlock(&log);
    }

    #[test]
    fn aliases_before_and_after_log_creation_keep_one_session_owner() {
        let tmp = tempdir();
        let registry = registry();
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
        let registry = registry();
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
        let registry = registry();
        let first = registry.session(&upper).unwrap();
        let second = registry.session(&lower).unwrap();
        let same = inode(&upper) == inode(&lower);
        assert_eq!(Arc::ptr_eq(&first, &second), same);
        assert_eq!(registry.snapshot().len(), if same { 1 } else { 2 });
    }
    #[test]
    fn maintenance_cannot_evict_a_session_between_lookup_and_admission() {
        let tmp = tempdir();
        let registry = registry();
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
        let registry = registry();
        let path = tmp.path().join("started");
        let held: Arc<Mutex<Option<Arc<Session>>>> = Arc::new(Mutex::new(None));
        let (created, start) = (held.clone(), registry.clone());
        *lock(&registry.after_snapshot) = Some(Box::new(move || {
            *lock(&created) = Some(start.session(&path).unwrap());
        }));
        registry.maintain();
        let owner = lock(&held).as_ref().map(Arc::downgrade);
        let owner = owner.expect("a caller mid-start keeps its owner registered");
        assert_eq!(registry.snapshot().len(), 1);
        assert!(owner.upgrade().is_some());
        lock(&held).take();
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
        let (registry, reaper) = reaped();
        let release = blocked(&reaper);
        for _ in 1..32 {
            retire(&reaper);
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
        let extra = registry.session(&tmp.path().join("extra")).err().unwrap();
        assert_eq!(extra.name(), "RuntimeSessionLimit");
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
        let (registry, reaper) = reaped();
        let weak = Arc::downgrade(&registry.session(&tmp.path().join("idle")).unwrap());
        let release = blocked(&reaper);
        let (done, returned) = std::sync::mpsc::sync_channel(1);
        let dropping = std::thread::spawn(move || {
            drop(registry);
            done.send(()).unwrap();
        });
        returned.recv_timeout(lh_testkit::HANG).unwrap();
        dropping.join().unwrap();
        let kept = "final owners stay owned by cleanup, not the dropping thread";
        assert!(weak.upgrade().is_some(), "{kept}");
        assert!(!reaper.idle());
        release.send(()).unwrap();
        reaper.drain();
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn shared_question_budget_refuses_whole_and_reclaims_both_limits() {
        let budget = Arc::new(QuestionBudget::default());
        let refused = || budget.reserve(1).err().unwrap().name();
        let mut charges: Vec<_> = (0..65).map(|_| budget.reserve(1).unwrap()).collect();
        assert_eq!(refused(), "RuntimeQuestionLimit");
        assert_eq!(*budget.0.lock().unwrap(), (65, 65));
        drop(charges.pop());
        charges.push(budget.reserve(1).unwrap());
        drop(charges);
        assert_eq!(*budget.0.lock().unwrap(), (0, 0));
        let full = budget.reserve(1024 * 1024).unwrap();
        assert_eq!(refused(), "RuntimeQuestionLimit");
        assert_eq!(*budget.0.lock().unwrap(), (1, 1024 * 1024));
        drop(full);
        assert_eq!(*budget.0.lock().unwrap(), (0, 0));
    }
}
