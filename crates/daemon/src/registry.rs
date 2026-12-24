//! Every session the daemon owns, by id.
//!
//! The registry is one more actor: a thread, a mailbox, no lock. It alone
//! holds the sessions' handles, so it alone knows which are live. Mail for a
//! session goes through it: a session that is not live is started for its
//! mail, and one that nothing runs in and nobody views is retired when the
//! live ones pass the budget. That is how a parent of a hundred children
//! stays within the process's descriptors.
//!
//! It keeps a [`Brief`] of every session it has heard of, which is the list
//! every client shows. And it is where a parent's `agent` calls meet the
//! children: a send starts the child or mails it, a wait is answered when a
//! child's report says its turn is over.
//!
//! A report may be older than the mail sent since. So every input mailed to
//! a session is followed by a mark, and the session counts as running until
//! a report names the last mark.
use crate::{
    actor::{Handle, Mail, Report, Sink, Watcher},
    log,
};
use agents::{Ask, Reply};
use lh_client::{
    protocol::{Asked, Down, Event, Loadable, Offer},
    record::{COMPLETION_TEXT_LIMIT, Completion, Outcome, Seq},
    roster::Brief,
};
use lh_core::{
    error::{Error, Fact, Result},
    grant::Grant,
    model::Effort,
    time::{Moment, Wall},
    value::{Kind, Ref, VALUE_LIMIT},
};
use lh_host::{
    clock::Clock,
    file::{self, Directory},
    objects::Objects,
    session::id,
};
use lh_session::machine::Input;
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc,
        mpsc::{Receiver, Sender, channel},
    },
    time::Duration,
};

pub mod agents;
pub mod archive;
mod beside;
mod fork;
mod fs;
pub mod scan;

/// The file beside a log that holds the last `done` record somebody saw.
pub const SEEN: &str = ".seen";

/// Who tells a parent, in its log, that agents it started ended a turn.
pub const CHILDREN: &str = "0000000000000001";

/// How long a shutdown waits for the sessions to stop before closing what
/// is left where it is.
pub const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

/// How often the wall clock is looked at while a session waits to go on: a
/// machine that slept, or whose clock was set, is late by this at most.
const LOOK_MS: u64 = 60_000;

/// What starts a session's actor.
pub trait Host {
    /// Starts a session on a thread of its own.
    fn start(&mut self, start: Start<'_>) -> Result<Handle>;

    /// The profiles a person can start a session of, the default first.
    /// A host that knows one kind of session names none.
    fn profiles(&self) -> Result<Vec<Offer>> {
        Ok(Vec::new())
    }

    /// The files a person can send along with a prompt in a session of
    /// `profile`, the default's when it is empty.
    fn loadable(&self, _profile: &str) -> Result<Vec<Loadable>> {
        Ok(Vec::new())
    }

    /// The models a session can be switched to, by the names `--model`
    /// accepts, in the order the configuration writes them.
    fn models(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
}

/// A session to start.
pub struct Start<'a> {
    pub id: &'a str,
    pub dir: &'a Directory,
    /// Given with a session that has no log yet.
    pub birth: Option<&'a Birth>,
    /// Where its actor reports.
    pub watcher: Watcher,
    /// Where its workers bring its `agent` calls.
    pub registry: Sender<Post>,
}

/// What a new session is started with, as the person asked: the fields of
/// [`Birth`] that come from the request, before the registry sets its grant.
pub struct Request {
    pub profile: String,
    pub tree: Option<(bool, bool)>,
    pub directory: Option<PathBuf>,
    pub shells: Vec<(Option<String>, String)>,
    pub model: Option<String>,
    pub effort: Option<Effort>,
}

/// What a new session begins with.
pub struct Birth {
    pub profile: String,
    pub grant: Option<Arc<Grant>>,
    /// A new root's auto/attended flags; children inherit their parent grant.
    pub tree: Option<(bool, bool)>,
    /// Where the profile's shells run: an agent's is where its parent's
    /// were. Empty is the home of whoever owns the sessions, none is
    /// where the owner runs.
    pub directory: Option<PathBuf>,
    /// Where each shell runs, as the person asked with the session's
    /// start: the target of the shell it names, or of the profile's first
    /// shell when it names none. A child has none of its own.
    pub shells: Vec<(Option<String>, String)>,
    /// The model it runs on. The person's choice at the session's start, a
    /// model of the owner's configuration, comes first. A child then takes
    /// its parent's `agents` entry's model, when that names one; else the
    /// model its own profile names.
    pub model: Option<String>,
    /// The efforts it prefers, in order: the first its model offers wins,
    /// ahead of its profile's own. A child's are its `agents` entry's, a
    /// root's is the one the person chose for it.
    pub effort: Option<Vec<Effort>>,
}

pub enum Post {
    /// Mail for the session `id`, which is started if it is not live.
    Mail {
        id: String,
        mail: Mail,
    },
    /// Stop `id`, and when `children` is true also stop its busy descendants.
    Stop {
        id: String,
        children: bool,
    },
    /// The session `id`, made if it has no log: a name under the root, not
    /// a child's. Without one, a new session. The reply is its id.
    Create {
        id: Option<String>,
        profile: String,
        tree: Option<(bool, bool)>,
        directory: Option<PathBuf>,
        /// Where each shell runs, as `Up::Create` carries it.
        shells: Vec<(Option<String>, String)>,
        /// The model it runs on, as `Up::Create` carries it.
        model: Option<String>,
        /// The effort it begins at, as `Up::Create` carries it.
        effort: Option<Effort>,
        /// Whether the session is put away as it begins.
        archived: bool,
        reply: Sink<Result<String>>,
    },
    /// Which profiles a new session can be of.
    Profiles(Sink<Result<Vec<Offer>>>),
    /// Which models a session can be switched to.
    Models(Sink<Result<Vec<String>>>),
    /// The files a prompt can be sent with in a session of `profile`.
    Loadable {
        profile: String,
        reply: Sink<Result<Vec<Loadable>>>,
    },
    /// A session's actor says how it stands. `life` is which start of the
    /// session speaks; 0 is a session nobody owns, read from its log.
    Report {
        id: String,
        life: u64,
        report: Box<Report>,
    },
    /// The `agent` call of the session `parent`.
    Agent {
        parent: String,
        ask: Ask,
        reply: Reply,
    },
    /// A child completion's full answer was stored (or not) off the registry
    /// thread; it is now ready to wake or enter its parent.
    CompletionStored {
        parent: String,
        child: String,
        seq: Seq,
        completion: Completion,
        stored: std::result::Result<Ref, String>,
    },
    /// Delivers a deferred reply queued behind earlier `Post`s (such as `Report`
    /// and `Mail`) so clients observe `Down::Briefs` before `Down::Created`/`Done`.
    Reply(Box<dyn FnOnce() + Send>),
    /// Somebody looked at how a turn ended.
    Seen {
        id: String,
        seq: Seq,
    },
    /// A client lists the sessions: all that are known at once, then each
    /// one again when it changes, and those that leave.
    Watch(Sink<Down>),
    /// Put the session `id` away, or bring it back: see `archive`.
    Archive {
        id: String,
        back: bool,
        reply: Sink<Result<()>>,
    },
    /// Delete the session `id`, with every agent beneath it: see `delete`.
    /// The reply says when the files are gone, or why not.
    Delete {
        id: String,
        reply: Sink<Result<()>>,
    },
    /// Make the session `id` again, with all beneath it, as a new session
    /// a person began: see `fork`. The reply is the copy's id.
    Fork {
        id: String,
        /// Whether the copy is put away as it is made.
        archived: bool,
        reply: Sink<Result<String>>,
    },
    /// A filesystem job's thread is done with its slot: a deferred
    /// completion may take it.
    FsFreed(fs::Freed),
    /// The time `deadline` named came.
    Tick,
    /// A client that would start another lh as the owner came, and nobody
    /// else is here. With no turn running the owner leaves for it, as on
    /// `Close`. The reply is whether it leaves.
    Yield(Sink<bool>),
    /// Nobody has been here for a while. The owner leaves as for `Yield`,
    /// unless a session waits to go on by itself: nobody else would wake it.
    Rest(Sink<bool>),
    /// Stops turns, then closes all actors: when every turn has stopped,
    /// or when `SHUTDOWN_WAIT` is up.
    Shutdown,
    Close,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Stopping {
    /// Only this session is stopping; its running descendants may still start agents.
    SelfOnly,
    /// This session and its subtree are stopping; nothing under it may start agents.
    Tree,
}

struct Entry {
    handle: Handle,
    life: u64,
    /// The last mark mailed.
    mark: u64,
    /// The mark its last report named. None before the first report.
    told: Option<u64>,
    /// When mail last went to it, as a count.
    used: u64,
    /// It was asked to retire: mail waits here until it answers.
    held: Option<Vec<Mail>>,
    /// It would not retire, and is not asked again until a session starts.
    stays: bool,
    stopping: Option<(Stopping, u64)>,
    /// The mark at which this session's parent issued `Ask::Stop`.
    parent_stop_mark: Option<u64>,
    /// The mark of a stop sent to this session because a tree stop named
    /// one of its ancestors. Its cancelled turn is not news to its parent.
    stopped_under_parent: Option<u64>,
}

/// A session that goes on by itself.
struct Wait {
    at: Wall,
    /// It was called: one that could not start is not called again for the
    /// same wait, or a session that cannot open would be opened forever.
    called: bool,
}

struct Known {
    brief: Brief,
    /// Waiting approval and the monotonic sequence when it started waiting.
    asked: Option<(u64, Asked)>,
    views: usize,
    /// The `done` of a child that its parent has been told of.
    told: Option<Seq>,
    /// The latest `done` of a child whose completion is being stored or was
    /// submitted to its parent, so one turn is completed once.
    sent: Option<Seq>,
}

/// How many child answers may wait for a filesystem slot to store them.
const PENDING_COMPLETIONS: usize = 64;
/// How many stored completions may wait to be delivered to their parent.
const READY_COMPLETIONS: usize = 256;

struct PendingCompletion {
    parent: String,
    child: String,
    seq: Seq,
    answer: Arc<str>,
    completion: Completion,
}

struct ReadyCompletion {
    parent: String,
    child: String,
    seq: Seq,
    completion: Completion,
}

pub struct Registry<H> {
    root: PathBuf,
    host: H,
    inbox: Sender<Post>,
    /// How many sessions stay live when some could go.
    budget: usize,
    live: BTreeMap<String, Entry>,
    known: BTreeMap<String, Known>,
    pending_completions: VecDeque<PendingCompletion>,
    ready_completions: VecDeque<ReadyCompletion>,
    watchers: Vec<Sink<Down>>,
    lives: u64,
    used: u64,
    asked_seq: u64,
    /// When the registry stops taking turns and closes what is left: a
    /// shutdown's deadline, and `None` until one begins.
    shutdown_at: Option<Moment>,
    /// The sessions that go on by themselves.
    waits: BTreeMap<String, Wait>,
    /// What tells that the time of one of them came: a registry that runs on
    /// no clock calls none.
    clock: Option<Clock>,
    /// Bounded filesystem jobs; cancelled and joined on drop.
    fs: fs::FsJobs,
}

fn unknown(id: &str) -> Error {
    Error::new(Error::UNKNOWN_SESSION).with(Fact::Detail("session", id.into()))
}

/// Whether `mail` only applies to an already-live session and must never cold-wake one.
fn live_only(mail: &Mail) -> bool {
    matches!(
        mail,
        Mail::Leave
            | Mail::Input(
                Input::Stop | Input::Steer | Input::Withdraw { .. } | Input::Answer { .. }
            )
    )
}

/// Queues a reply through the registry mailbox so it runs strictly after any
/// `Post::Report` or `Post::Mail` already enqueued; falls back to running
/// inline if the registry has already closed.
pub(super) fn respond(inbox: &Sender<Post>, send: impl FnOnce() + Send + 'static) {
    if let Err(unsent) = inbox.send(Post::Reply(Box::new(send)))
        && let Post::Reply(send) = unsent.0
    {
        send();
    }
}

/// Tells whoever sent `mail` that its session did not take it.
fn refuse(mail: Mail, error: &Error) {
    match mail {
        Mail::Subscribe { mut view, .. } => {
            view.send(Event::Fault(lh_client::protocol::WireError::from(error)));
        }
        Mail::Read { mut reply, .. } => {
            reply.send(Err(error.clone()));
        }
        Mail::Context { mut reply } => {
            reply.send(Err(error.clone()));
        }
        Mail::Submit { mut taken, .. } => {
            taken.send(Err(lh_client::protocol::WireError::from(error)));
        }
        Mail::Warm { mut done, .. } => {
            done.send(Err(lh_client::protocol::WireError::from(error)));
        }
        Mail::Upload { mut reply, .. } => {
            reply.send(Err(lh_client::protocol::WireError::from(error)));
        }
        // A draft no session took is the person's still: a client hears it was
        // not kept, and keeps it to save again.
        Mail::Draft { mut reply, .. } => {
            reply.send(Err(error.clone()));
        }
        // Unkeyed internal inputs have no remote sender.
        _ => {}
    }
}

impl<H: Host> Registry<H> {
    /// The registry of the sessions under `root`.
    pub fn new(root: PathBuf, host: H, budget: usize) -> (Self, Receiver<Post>) {
        let (inbox, mailbox) = channel();

        beside::sweep(&root);

        let fs = fs::FsJobs::new(inbox.clone());
        let registry = Self {
            root,
            host,
            inbox,
            budget,
            live: BTreeMap::new(),
            known: BTreeMap::new(),
            pending_completions: VecDeque::new(),
            ready_completions: VecDeque::new(),
            watchers: Vec::new(),
            lives: 0,
            used: 0,
            asked_seq: 0,
            shutdown_at: None,
            waits: BTreeMap::new(),
            clock: None,
            fs,
        };
        (registry, mailbox)
    }

    /// Filesystem jobs at once, past which a delete, fork or restore is refused.
    pub fn fs_most(&mut self, most: usize) {
        self.fs.most = most;
    }

    pub fn inbox(&self) -> Sender<Post> {
        self.inbox.clone()
    }

    pub fn host(&mut self) -> &mut H {
        &mut self.host
    }

    /// When the registry wants `Post::Tick` unless other mail comes first.
    pub fn deadline(&self) -> Option<Moment> {
        let woken = self.clock.as_ref().and_then(|clock| {
            let first = self.waiting().map(|(_, at)| at).min()?;
            let left = first.since(clock.wall()).min(LOOK_MS);

            Some(clock.moment().after(left))
        });

        self.shutdown_at.or(woken)
    }

    /// The sessions still to be called, and when.
    fn waiting(&self) -> impl Iterator<Item = (&String, Wall)> {
        (self.waits.iter())
            .filter(|(_, wait)| !wait.called)
            .map(|(id, wait)| (id, wait.at))
    }

    /// Calls each session whose time to go on by itself came. It is called
    /// once: one that could not start stands as it is.
    fn call_due(&mut self) {
        let Some(clock) = &self.clock else {
            return;
        };
        let now = clock.wall();
        let due: Vec<String> = (self.waiting())
            .filter(|(_, at)| *at <= now)
            .map(|(id, _)| id.clone())
            .collect();

        for id in due {
            if let Some(wait) = self.waits.get_mut(&id) {
                wait.called = true;
            }
            let _ = self.forward(&id, Mail::Input(Input::Due), None);
        }
    }

    /// Begins a shutdown: no more turns are taken, and the sessions have
    /// until `SHUTDOWN_WAIT` has passed to stop before they are closed as
    /// they are.
    fn close_by(&mut self, now: Moment) {
        let wait = SHUTDOWN_WAIT.as_millis() as u64;

        self.shutdown_at.get_or_insert(now.after(wait));
    }

    /// The thread's body: mail until `Close`, a tick when one is due.
    pub fn run(self, mailbox: Receiver<Post>, clock: impl Fn() -> Moment) {
        self.run_paced(mailbox, None, clock);
    }

    /// Has the registry call the sessions that go on by themselves when
    /// `clock` says it is time.
    pub fn wakes_by(&mut self, clock: &Clock) {
        self.clock = Some(clock.clone());
    }

    /// Runs the registry on `clock`, slicing waits when `clock` is synthetic.
    pub fn run_on(mut self, mailbox: Receiver<Post>, clock: &Clock) {
        self.wakes_by(clock);
        let cap = (!clock.runs()).then_some(std::time::Duration::from_millis(2));
        self.run_paced(mailbox, cap, || clock.moment());
    }

    fn run_paced(
        self,
        mailbox: Receiver<Post>,
        poll_cap: Option<std::time::Duration>,
        clock: impl Fn() -> Moment,
    ) {
        crate::run_until_deadline(
            self,
            mailbox,
            |registry| registry.deadline().map(|due| due.since(clock())),
            poll_cap,
            || Post::Tick,
            |registry, post| registry.deliver(post, clock()),
        );
    }

    /// Takes one piece of mail. False when the registry is done.
    pub fn deliver(&mut self, post: Post, now: Moment) -> bool {
        match post {
            // Whoever sent mail that is not taken is told by `forward`.
            Post::Mail { id, mail } => {
                let _ = self.forward(&id, mail, None);
            }

            Post::Stop { id, children } => {
                let _ = self.stop_tree(&id, children);
            }

            Post::Create {
                id,
                profile,
                tree,
                directory,
                shells,
                model,
                effort,
                archived,
                mut reply,
            } => {
                let start = Request {
                    profile,
                    tree,
                    directory,
                    shells,
                    model,
                    effort,
                };
                let made = self.create(id, start, archived);
                let _ = reply.send(made);
            }

            Post::Profiles(mut reply) => {
                let _ = reply.send(self.host.profiles());
            }

            Post::Models(mut reply) => {
                let _ = reply.send(self.host.models());
            }

            Post::Loadable { profile, mut reply } => {
                let _ = reply.send(self.host.loadable(&profile));
            }

            Post::Report { id, life, report } => self.report(&id, life, *report),

            Post::Agent { parent, ask, reply } => self.agent(parent, ask, reply),

            Post::CompletionStored {
                parent,
                child,
                seq,
                completion,
                stored,
            } => self.completion_stored(parent, child, seq, completion, stored),

            Post::Reply(reply) => reply(),

            Post::Seen { id, seq } => self.seen(&id, seq),

            Post::Watch(mut watcher) => {
                let briefs = self.known.values().map(|known| known.brief.clone());
                let briefs = briefs.collect();

                let mut pending: Vec<(u64, &str, &Asked)> = self
                    .known
                    .iter()
                    .filter_map(|(id, known)| {
                        known
                            .asked
                            .as_ref()
                            .map(|(seq, asked)| (*seq, id.as_str(), asked))
                    })
                    .collect();
                pending.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));

                let ok = watcher.send(Down::Briefs { briefs })
                    && pending.into_iter().all(|(_, id, asked)| {
                        watcher.send(Down::Asked {
                            session: id.to_owned(),
                            asked: Some(asked.clone()),
                        })
                    });

                if ok {
                    self.watchers.push(watcher);
                }
            }

            Post::Archive {
                id,
                back,
                mut reply,
            } => {
                let done = match back {
                    false => self.archive(&id),
                    true => self.restore(&id),
                };
                let _ = reply.send(done);
            }

            Post::Delete { id, reply } => self.delete(&id, reply),

            Post::Fork {
                id,
                archived,
                reply,
            } => self.fork(&id, archived, reply),

            Post::FsFreed(freed) => self.fs.release(freed),

            Post::Tick => {}

            Post::Rest(mut reply) if self.waiting().next().is_some() => {
                let _ = reply.send(false);
            }

            Post::Yield(mut reply) | Post::Rest(mut reply) => {
                let idle = self.live.keys().all(|id| !self.busy(id));

                let _ = reply.send(idle);
                if idle {
                    self.close_by(now);
                }
            }

            Post::Shutdown => {
                self.fs.cancel();
                self.close_by(now);
                let ids: Vec<_> = self
                    .live
                    .keys()
                    .filter(|id| self.busy(id))
                    .cloned()
                    .collect();
                for id in ids {
                    if self
                        .forward_one(&id, Mail::Input(Input::Stop), None)
                        .is_ok()
                    {
                        self.mark_stopping(&id, Stopping::Tree);
                    }
                }
            }

            Post::Close => {
                self.fs.cancel();
                for entry in self.live.values() {
                    let _ = entry.handle.mail(Mail::Close);
                }
                return false;
            }
        }

        // A shutdown ends when every turn has stopped, or when waiting for
        // one that will not stop has taken `SHUTDOWN_WAIT`.
        if let Some(deadline) = self.shutdown_at {
            let stopped = self.live.keys().all(|id| !self.busy(id));

            if deadline <= now || stopped {
                for entry in self.live.values() {
                    let _ = entry.handle.mail(Mail::Close);
                }
                return false;
            }
        }

        if self.shutdown_at.is_none() {
            self.call_due();
        }
        self.pump_completions();
        self.trim();
        true
    }

    /// Whether a turn runs in `id`, or may: a session that is not live does
    /// not run, and a live one runs until it reports otherwise about all
    /// its mail.
    fn busy(&self, id: &str) -> bool {
        let Some(entry) = self.live.get(id) else {
            return false;
        };
        let runs = |known: &Known| known.brief.phase.is_some();

        entry.told != Some(entry.mark) || self.known.get(id).is_some_and(runs)
    }

    /// Where `id` sits on disk: a canonical id already in `self.known` skips
    /// `read_dir` via `id::place`, falling back to `id::find` if a folded key
    /// was recorded; unknown ids go straight through `id::find`.
    pub(super) fn locate(&self, id: &str) -> Option<PathBuf> {
        if self.known.contains_key(id) {
            id::place(&self.root, id).or_else(|| id::find(&self.root, id))
        } else {
            id::find(&self.root, id)
        }
    }

    /// The directory of `id`. A child's is made if `make` and it is new.
    fn directory(&self, id: &str, make: bool) -> Result<Directory> {
        if !id::valid_id(id) {
            return Err(unknown(id));
        }
        if let Some(path) = self.locate(id) {
            return Directory::open(&path);
        }
        if !make {
            return Err(unknown(id));
        }

        let (parent, name) = id.rsplit_once('/').ok_or_else(|| unknown(id))?;
        let parent = self.locate(parent).ok_or_else(|| unknown(id))?;

        let agents = parent.join("agents");
        file::create_dir(&agents)?;
        Directory::create(&agents.join(name))
    }

    /// The live entry of `id`, started if it is not. `birth` is for a child
    /// that may be new.
    fn wake(&mut self, id: &str, birth: Option<&Birth>) -> Result<&mut Entry> {
        if !self.live.contains_key(id) {
            let dir = self.directory(id, birth.is_some())?;
            let new = !dir.path().join(log::NAME).exists();

            self.lives += 1;
            let life = self.lives;

            let inbox = self.inbox.clone();
            let name = id.to_owned();
            let watcher: Watcher = Box::new(move |report| {
                let id = name.clone();
                let report = Box::new(report);
                let _ = inbox.send(Post::Report { id, life, report });
            });

            let handle = self.host.start(Start {
                id,
                dir: &dir,
                birth: birth.filter(|_| new),
                watcher,
                registry: self.inbox.clone(),
            })?;

            // A start is when those that would not retire are asked again.
            for entry in self.live.values_mut() {
                entry.stays = false;
            }

            let entry = Entry {
                handle,
                life,
                mark: 0,
                told: None,
                used: 0,
                held: None,
                stays: false,
                stopping: None,
                parent_stop_mark: None,
                stopped_under_parent: None,
            };
            self.live.insert(id.to_owned(), entry);
        }

        Ok(self.live.get_mut(id).expect("it is live"))
    }

    fn create(&mut self, id: Option<String>, start: Request, archived: bool) -> Result<String> {
        let id = match id {
            Some(id) if id::valid_id(&id) && !id.contains('/') => id,
            Some(id) => return Err(unknown(&id)),
            None => id::new_id()?,
        };
        let home = self.root.join(&id);
        file::create_dir(&home)?;
        if archived {
            file::mark(&home.join(archive::MARKER))?;
        }

        let birth = Birth {
            profile: start.profile,
            grant: None,
            tree: start.tree,
            directory: start.directory,
            shells: start.shells,
            model: start.model,
            effort: start.effort.map(|effort| vec![effort]),
        };
        self.wake(&id, Some(&birth))?;
        Ok(id)
    }

    /// Mails a session, starting it first if it is not live (except for
    /// live-only control signals, which are dropped when `id` is not live).
    /// When the session cannot take the mail, its sender is told why.
    fn forward(&mut self, id: &str, mail: Mail, birth: Option<&Birth>) -> Result<()> {
        if matches!(mail, Mail::Input(Input::Stop)) {
            return self.stop_tree(id, true);
        }

        self.forward_one(id, mail, birth)
    }

    /// Marks `id` as stopping with `scope` at its current mark, never
    /// downgrading `Tree` to `SelfOnly`.
    fn mark_stopping(&mut self, id: &str, scope: Stopping) {
        if let Some(entry) = self.live.get_mut(id) {
            let mark = entry.mark;
            entry.stopping = match (entry.stopping, scope) {
                (Some((Stopping::Tree, prev)), _) | (Some((_, prev)), Stopping::Tree) => {
                    Some((Stopping::Tree, prev.max(mark)))
                }
                (Some((Stopping::SelfOnly, prev)), Stopping::SelfOnly) => {
                    Some((Stopping::SelfOnly, prev.max(mark)))
                }
                (None, scope) => Some((scope, mark)),
            };
        }
    }

    /// Stops `id` (if busy), and optionally every busy descendant under `id/`.
    pub(super) fn stop_tree(&mut self, id: &str, children: bool) -> Result<()> {
        let descendants: Vec<_> = if children {
            let prefix = format!("{id}/");
            self.live
                .keys()
                .filter(|other| other.starts_with(&prefix) && self.busy(other))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };

        let scope = if children {
            Stopping::Tree
        } else {
            Stopping::SelfOnly
        };

        let forwarded = if self.busy(id) {
            let sent = self.forward_one(id, Mail::Input(Input::Stop), None);
            if sent.is_ok() {
                self.mark_stopping(id, scope);
            }
            sent
        } else {
            Ok(())
        };

        for child in descendants {
            if self
                .forward_one(&child, Mail::Input(Input::Stop), None)
                .is_ok()
            {
                self.mark_stopping(&child, Stopping::Tree);
                if let Some(entry) = self.live.get_mut(&child) {
                    entry.stopped_under_parent = Some(entry.mark);
                }
            }
        }
        forwarded
    }

    /// Delivers once without recursively expanding a tree stop.
    fn forward_one(&mut self, id: &str, mut mail: Mail, birth: Option<&Birth>) -> Result<()> {
        let only_live = live_only(&mail);
        if only_live && !self.live.contains_key(id) {
            return Ok(());
        }

        // A session that is nowhere is refused, rather than woken, as a warm
        // of it says so.
        if matches!(mail, Mail::Warm { .. })
            && !self.live.contains_key(id)
            && self.locate(id).is_none()
        {
            let error = unknown(id);
            refuse(mail, &error);

            return Err(error);
        }

        self.used += 1;
        let used = self.used;

        // An actor that left without a word is started again, once.
        for _ in 0..2 {
            if only_live && !self.live.contains_key(id) {
                return Ok(());
            }
            let entry = match self.wake(id, birth) {
                Ok(entry) => entry,
                Err(error) => {
                    refuse(mail, &error);
                    return Err(error);
                }
            };
            entry.used = used;

            let input = matches!(
                mail,
                Mail::Input(_) | Mail::Submit { .. } | Mail::Warm { .. }
            );
            let next_mark = entry.mark + u64::from(input);
            if let Mail::Submit { mark, .. } = &mut mail {
                *mark = next_mark;
            }

            if let Some(held) = &mut entry.held {
                held.push(mail);
                entry.mark = next_mark;
                return Ok(());
            }

            match entry.handle.mail(mail) {
                Ok(()) => {
                    if input {
                        entry.mark = next_mark;
                        let _ = entry.handle.mail(Mail::Mark(entry.mark));
                    }
                    return Ok(());
                }
                Err(unsent) => {
                    mail = *unsent;
                    self.live.remove(id);
                }
            }
        }

        let error = Error::new("SessionGone");
        refuse(mail, &error);
        Err(error)
    }

    fn report(&mut self, id: &str, life: u64, report: Report) {
        let mut parent_stopped = false;
        // A first look at a session nobody owns is only heard while the disk
        // still holds it: one deleted meanwhile is of nothing.
        let on_disk = life == 0 && !self.live.contains_key(id) && self.locate(id).is_some();

        match self.live.get_mut(id) {
            Some(entry) if entry.life == life => {
                entry.told = Some(report.mark);

                if report.gone {
                    let entry = self.live.remove(id).expect("it is live");
                    let stopped_by_parent = entry
                        .parent_stop_mark
                        .is_some_and(|mark| report.mark >= mark)
                        || entry
                            .stopped_under_parent
                            .is_some_and(|mark| report.mark >= mark);
                    let pending_parent_stop = entry
                        .parent_stop_mark
                        .is_some_and(|mark| report.mark < mark);
                    let pending_stop = entry
                        .stopping
                        .filter(|&(_, mark)| report.mark < mark)
                        .map(|(scope, _)| scope);
                    self.learn(id, report, stopped_by_parent);

                    // What came for it while it left starts it again without
                    // expanding a held `SelfOnly` stop into a tree stop.
                    for mail in entry.held.into_iter().flatten() {
                        let is_stop = matches!(mail, Mail::Input(Input::Stop));
                        if self.forward_one(id, mail, None).is_ok() && is_stop {
                            if let Some(scope) = pending_stop {
                                self.mark_stopping(id, scope);
                            }
                            if pending_parent_stop && let Some(fresh) = self.live.get_mut(id) {
                                fresh.parent_stop_mark = Some(fresh.mark);
                            }
                        }
                    }
                    return;
                }

                if let Some(held) = entry.held.take() {
                    entry.stays = true;

                    for mail in held {
                        let _ = entry.handle.mail(mail);
                    }
                    let _ = entry.handle.mail(Mail::Mark(entry.mark));
                }

                if report.phase.is_none() {
                    if entry.stopping.is_some_and(|(_, mark)| report.mark >= mark) {
                        entry.stopping = None;
                    }
                    if let Some(mark) = entry.stopped_under_parent
                        && report.mark >= mark
                    {
                        entry.stopped_under_parent = None;
                        parent_stopped = true;
                    }
                    if entry
                        .parent_stop_mark
                        .is_some_and(|mark| report.mark >= mark)
                    {
                        entry.parent_stop_mark = None;
                        parent_stopped = true;
                    }
                }
            }

            None if on_disk => {}

            // A word from an actor that is gone already, or of a session
            // that was put away or deleted.
            _ => return,
        }

        self.learn(id, report, parent_stopped);
    }

    /// Keeps what a report says, and tells the lists if the brief changed.
    fn learn(&mut self, id: &str, report: Report, parent_stopped: bool) {
        let seen = match self.known.get(id) {
            Some(known) => known.brief.seen,
            None => self.read_seen(id),
        };
        let current = report.ended.as_ref().map(|ended| ended.seq);
        let idle = report.phase.is_none();
        let answer = report.answer.clone().unwrap_or_else(|| Arc::from(""));
        let views = report.views;
        // How a turn ended before this process knew the session is no news.
        let (mut told, mut sent) = match self.known.get(id) {
            Some(known) => (known.told, known.sent),
            None => (current, current),
        };
        // A turn the parent itself stopped via `Ask::Stop` is already known to it.
        if parent_stopped
            && let Some(ended) = report.ended.as_ref()
            && ended.outcome == Outcome::Cancelled
            && told < Some(ended.seq)
        {
            told = Some(ended.seq);
            sent = Some(ended.seq);
        }

        let mut brief = report.brief(id, seen);
        match self.marker(id) {
            Ok(archived) => brief.archived = archived,
            Err(error) => {
                // Not "not archived": the last flag this list had is kept, and
                // with nothing known yet the session is shown, not archived,
                // and marked failed with why.
                let kept = self.known.get(id).map(|known| known.brief.archived);
                brief.archived = kept.unwrap_or(false);
                brief.fault = Some(format!("its archive marker cannot be read: {error}"));
            }
        }

        if self.known.get(id).is_none_or(|known| known.brief != brief) {
            self.publish(&brief);
        }

        let next_asked = report.asked.filter(|asked| {
            let down = Down::Asked {
                session: id.to_owned(),
                asked: Some(asked.clone()),
            };
            crate::transport::encode(&down, crate::transport::LINE_LIMIT).is_ok()
        });

        let previous_asked = self.known.get(id).and_then(|known| known.asked.as_ref());
        let (asked, notify_asked) = match (previous_asked, next_asked) {
            (Some((seq, prev)), Some(next)) if prev == &next => (Some((*seq, next)), None),
            (Some((seq, prev)), Some(next)) if prev.call.id == next.call.id => {
                (Some((*seq, next.clone())), Some(Some(next)))
            }
            (_, Some(next)) => {
                self.asked_seq = self.asked_seq.saturating_add(1);
                (Some((self.asked_seq, next.clone())), Some(Some(next)))
            }
            (Some(_), None) => (None, Some(None)),
            (None, None) => (None, None),
        };

        if let Some(asked) = notify_asked {
            self.tell(&Down::Asked {
                session: id.to_owned(),
                asked,
            });
        }

        // A child turn that ended while nobody had told its parent yet is
        // news: prepare one completion, bounded to the model's digest.
        let completion = if idle
            && let Some(seq) = current
            && sent < Some(seq)
        {
            match id.rsplit_once('/') {
                Some((parent, name)) => {
                    let completion = agents::completion(name, seq, &brief, &answer);
                    sent = Some(seq);
                    Some((parent.to_owned(), id.to_owned(), seq, answer, completion))
                }
                None => None,
            }
        } else {
            None
        };

        match brief.ended.as_ref().and_then(|ended| ended.resume_ms) {
            Some(at) if idle => {
                let called = self
                    .waits
                    .get(id)
                    .is_some_and(|wait| wait.called && wait.at == at);

                self.waits.insert(id.to_owned(), Wait { at, called });
            }
            _ => {
                self.waits.remove(id);
            }
        }

        let known = Known {
            brief,
            asked,
            views,
            told,
            sent,
        };
        self.known.insert(id.to_owned(), known);

        if let Some((parent, child, seq, answer, completion)) = completion {
            self.queue_completion(parent, child, seq, answer, completion);
        }
    }

    /// Queues a child completion for its answer to be stored in the parent's
    /// objects, or tells the parent directly when its queue is full.
    fn queue_completion(
        &mut self,
        parent: String,
        child: String,
        seq: Seq,
        answer: Arc<str>,
        mut completion: Completion,
    ) {
        if self.pending_completions.len() >= PENDING_COMPLETIONS {
            completion.problem = Some(agents::completion_text(
                "too many child answers are waiting to be stored",
                COMPLETION_TEXT_LIMIT,
                "the answer could not be stored",
            ));
            let item = ReadyCompletion {
                parent,
                child,
                seq,
                completion,
            };
            self.deliver_completion(item);
            return;
        }

        self.pending_completions.push_back(PendingCompletion {
            parent,
            child,
            seq,
            answer,
            completion,
        });
    }

    /// Records whether a child's full answer could be stored, then delivers
    /// the completion to its parent.
    fn completion_stored(
        &mut self,
        parent: String,
        child: String,
        seq: Seq,
        mut completion: Completion,
        stored: std::result::Result<Ref, String>,
    ) {
        match stored {
            Ok(value) => {
                completion.value = Some(value);
                completion.problem = None;
            }
            Err(why) => {
                let why = format!("the answer could not be stored: {why}");
                completion.value = None;
                completion.problem = Some(agents::completion_text(
                    &why,
                    COMPLETION_TEXT_LIMIT,
                    "the answer could not be stored",
                ));
            }
        }
        let item = ReadyCompletion {
            parent,
            child,
            seq,
            completion,
        };
        self.deliver_completion(item);
    }

    /// Sends one stored completion to its parent, waking an idle session.
    fn deliver_completion(&mut self, item: ReadyCompletion) {
        let mail = Mail::Input(Input::Completed(item.completion.clone()));
        match self.forward_one(&item.parent, mail, None) {
            Ok(()) => self.mark_told(&item.child, item.seq),
            Err(_) => {
                if self.ready_completions.len() >= READY_COMPLETIONS {
                    self.ready_completions.pop_front();
                }
                self.ready_completions.push_back(item);
            }
        }
    }

    /// Retries stored completions and starts filesystem storage for pending
    /// child answers while the bounded filesystem job pool has room.
    pub(super) fn pump_completions(&mut self) {
        while let Some(item) = self.ready_completions.pop_front() {
            let mail = Mail::Input(Input::Completed(item.completion.clone()));
            match self.forward_one(&item.parent, mail, None) {
                Ok(()) => self.mark_told(&item.child, item.seq),
                Err(_) => {
                    self.ready_completions.push_back(item);
                    break;
                }
            }
        }

        while !self.pending_completions.is_empty() {
            let parent = self
                .pending_completions
                .front()
                .expect("not empty")
                .parent
                .clone();
            let Some(parent_path) = self.locate(&parent) else {
                let item = self.pending_completions.pop_front().expect("not empty");
                let mut completion = item.completion;
                completion.problem = Some(agents::completion_text(
                    "the parent session is gone",
                    COMPLETION_TEXT_LIMIT,
                    "the answer could not be stored",
                ));
                self.deliver_completion(ReadyCompletion {
                    parent: item.parent,
                    child: item.child,
                    seq: item.seq,
                    completion,
                });
                continue;
            };

            let slot = match self.fs.reserve() {
                Ok(slot) => slot,
                Err(error) if error.name() == "FsBusy" => break,
                Err(error) => {
                    let item = self.pending_completions.pop_front().expect("not empty");
                    let why = format!("the answer could not be stored: {}", error.name());
                    let mut completion = item.completion;
                    completion.problem = Some(agents::completion_text(
                        &why,
                        COMPLETION_TEXT_LIMIT,
                        "the answer could not be stored",
                    ));
                    self.deliver_completion(ReadyCompletion {
                        parent: item.parent,
                        child: item.child,
                        seq: item.seq,
                        completion,
                    });
                    continue;
                }
            };

            let item = self.pending_completions.pop_front().expect("not empty");
            let inbox = self.inbox.clone();
            let job = Box::new(move |flag: &lh_host::cancel::Flag| {
                let stored = match lh_host::cancel::check(flag) {
                    Err(error) => Err(error.name().to_owned()),
                    Ok(()) => Objects::open(&parent_path)
                        .and_then(|objects| {
                            objects.put(item.answer.as_bytes(), VALUE_LIMIT, Kind::Bytes)
                        })
                        .map_err(|error| error.name().to_owned()),
                };
                let _ = inbox.send(Post::CompletionStored {
                    parent: item.parent,
                    child: item.child,
                    seq: item.seq,
                    completion: item.completion,
                    stored,
                });
            });
            let _ = slot.send(job);
        }
    }

    /// Whether the session `id` is put away, read from the marker in its
    /// root's directory. An error is not "not archived": it is returned.
    fn marker(&self, id: &str) -> Result<bool> {
        let root = id.split('/').next().unwrap_or(id);

        file::marked(&self.root.join(root).join(archive::MARKER))
    }

    fn publish(&mut self, brief: &Brief) {
        let briefs = vec![brief.clone()];

        self.tell(&Down::Briefs { briefs });
    }

    /// Tells every list, and forgets those nobody reads any more.
    fn tell(&mut self, down: &Down) {
        self.watchers
            .retain_mut(|watcher| watcher.send(down.clone()));
    }

    fn read_seen(&self, id: &str) -> Option<Seq> {
        let path = id::place(&self.root, id)?.join(SEEN);
        let text = file::read(&path, 32).ok()?;

        text.trim().parse().ok()
    }

    /// A mark that cannot be written is not kept either: the end stays
    /// unseen, which is what the disk will say after a restart.
    fn seen(&mut self, id: &str, seq: Seq) {
        let newer = |known: &&mut Known| known.brief.seen < Some(seq);
        let Some(known) = self.known.get_mut(id).filter(newer) else {
            return;
        };
        let Some(path) = id::place(&self.root, id) else {
            return;
        };

        let written = Directory::open(&path)
            .and_then(|dir| file::replace(&dir, SEEN, seq.to_string().as_bytes()));

        if written.is_ok() {
            known.brief.seen = Some(seq);

            let brief = known.brief.clone();
            self.publish(&brief);
        }
    }

    /// Asks sessions to retire while more are live than the budget: of
    /// those nothing runs in, one nobody views before one somebody may,
    /// then the one used longest ago.
    fn trim(&mut self) {
        loop {
            let leaving = self.live.values().filter(|entry| entry.held.is_some());
            if self.live.len() - leaving.count() <= self.budget {
                break;
            }

            let free = |(id, entry): &(&String, &Entry)| {
                entry.held.is_none() && !entry.stays && !self.busy(id)
            };
            let order = |(id, entry): &(&String, &Entry)| {
                let viewed = self.known.get(*id).is_some_and(|known| known.views > 0);
                (viewed, entry.used)
            };

            let pick = self.live.iter().filter(free).min_by_key(order);
            let Some(id) = pick.map(|(id, _)| id.clone()) else {
                break;
            };

            let entry = self.live.get_mut(&id).expect("it is live");
            match entry.handle.mail(Mail::Retire) {
                Ok(()) => entry.held = Some(Vec::new()),
                Err(_) => {
                    self.live.remove(&id);
                }
            }
        }
    }
}
