//! The runtime's client half: the private same-user authority's protocol,
//! the build identity that names it, discovery and autostart, and the
//! length-prefixed JSON frames over its Unix socket. Reads block with a
//! deadline; nothing here sleeps to look again. Interactive views use command
//! and watch sockets; synchronous scripts watch on their single command socket.
//! Watches answer on a session change, an incoming command, or their deadline. Admission keys belong to the client process, not a view or socket.
//! An ambiguous prompt admission is reconciled with the same key, never a fresh
//! submission. A positive prompt receipt requires journal synchronization. The server lives with the engine.
use crate::{
    clock::{Clock, Wake},
    config::Config,
    executor::Variables,
    file::{self, Directory, Open},
    socket,
};
use lh_core::lock;
use lh_core::{
    Task,
    authority::{Failure, Question, Receipt, Returned},
    conversation::PROMPT_LIMIT,
    error::{Error, Fact, Result},
    json,
    policy::Approval,
    projection::Reply as Owner,
    projection::{Answer, Follow, Read},
    record::Settings,
    wire::Effort,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, Read as _, Write as _},
    ops::Range,
    os::fd::AsRawFd,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
        net::UnixStream,
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// The value of one read, or the refusal this function answers instead: the
/// `?` of an [`Answer`], which carries a head or a fault but never a value.
macro_rules! ready {
    ($answer:expr) => {
        match $answer {
            Answer::Done(value) => value,
            refused => return refused.refused(),
        }
    };
}

/// Shared by every view in this client process, including replacement sockets.
struct AdmissionIdentity {
    client: String,
    next: AtomicU64,
}
static IDENTITY: OnceLock<Result<AdmissionIdentity>> = OnceLock::new();

/// Allocate only when intentionally submitting new work.
pub fn admission_key() -> Result<lh_core::input::Key> {
    let identity = IDENTITY
        .get_or_init(|| {
            let mut bytes = [0; 8];
            file::fill(&mut bytes)?;
            Ok(AdmissionIdentity {
                client: lh_core::digest::hex(&bytes),
                next: AtomicU64::new(0),
            })
        })
        .as_ref()
        .map_err(Clone::clone)?;
    let id = identity
        .next
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map_err(|_| Error::new("InputIdLimit"))?
        + 1;
    Ok(lh_core::input::Key {
        client: identity.client.clone(),
        id,
    })
}

/// Bytes of one frame.
pub const FRAME: usize = 8 * 1024 * 1024;
/// How long one frame, one connect, or an authority nobody attached waits.
pub const WAIT: Duration = Duration::from_secs(3);
/// The longest a watch waits for a change before it answers unchanged.
pub const WATCH: Duration = Duration::from_secs(25);
/// Autostarts one view tries before it reports the failure.
pub const STARTS: usize = 3;
/// How often a starting view looks for the authority it launched: often, as a
/// failed look costs one refused connect. `STARTUP_LOOKS` of them bound the
/// start at 5 s.
const STARTUP_POLL: Duration = Duration::from_millis(2);
const STARTUP_LOOKS: usize = 2500;

/// Everything a view cannot read from the session's files, asked whole: there is
/// no cursor, so a view that joined late reads the reply and the turn's live
/// file, and asks again.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Status {
    pub incarnation: String,
    /// Ephemeral cache refresh state, including the latest policy decision.
    pub warming: lh_core::warming::Status,
    /// The run holding the session: whether work still runs is this, never
    /// the log's lock.
    pub busy: Option<u64>,
    pub status: Option<lh_core::status::Status>,
    pub seen: Option<u64>,
    pub queued: Vec<Receipt>,
    pub questions: Vec<Question>,
    pub returned: Vec<Returned>,
    /// The run that ended last and what it reported, when no `Done` of the
    /// log says it. Kept until the next run ends.
    pub failure: Option<Failure>,
    /// How the last run this view admitted itself ended, kept until it
    /// admits another: another view's later run never hides it.
    pub ended: Option<Failure>,
    /// The warnings since the view last asked, with the sequence each was
    /// published at. A warning can echo what the provider said or what was
    /// asked, so no file holds one: they live in this process's memory,
    /// bounded, and a view that joins after them still reads them here.
    pub warnings: Vec<(u64, String)>,
    /// The last run faulted the session's log: views show `LOG_FAILED`
    /// until a run reopens it.
    pub log_failed: bool,
}
/// A durable prompt admission or a control launch. Only a prompt has an input
/// receipt; run/control correlation is never represented by input zero.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Admission {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt: Option<Receipt>,
    pub run: u64,
    pub queued: bool,
    pub log_end: Option<u64>,
}
impl Admission {
    /// A prompt consumer must explicitly require a durable input identity.
    pub fn prompt_receipt(&self) -> Result<&Receipt> {
        self.receipt
            .as_ref()
            .ok_or(Error::new(Error::RUNTIME_PROTOCOL))
    }
}
/// A definitive preflight refusal is not a durable receipt. Scripted callers
/// still receive the original completion/diagnostic, after idle publication.
pub enum AdmitReply {
    Admitted(Admission),
    Refused(Box<Failure>),
}
impl AdmitReply {
    pub fn into_result(self) -> Result<Admission> {
        match self {
            Self::Admitted(admission) => Ok(admission),
            Self::Refused(failure) => Err(remote_error(
                failure
                    .error
                    .unwrap_or_else(|| "RuntimeEngineFailed".into()),
            )),
        }
    }
}
/// The one admission a view asks for. `expected` is the run the view saw:
/// idle (`None`) starts work, the same busy run queues a prompt for its next
/// pause, and anything else is `RuntimeChanged`. A non-prompt task never
/// queues. A scripted root is idle-only (`SessionBusy`), takes the one-shot
/// `name`, and never claims another view's returned input.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Admit {
    pub task: Task,
    /// The log length the view read, so work never starts over an unread log.
    pub seen: Option<u64>,
    pub expected: Option<u64>,
    pub scripted: bool,
    pub name: Option<String>,
}
/// What a stop did: stopped the run, stopped its own work while its running
/// children go on (another stop stops them), found it already stopping, or
/// found it ended before the stop arrived.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stop {
    Stopped,
    Waiting { children: u64 },
    AlreadyStopping,
    Ended,
}

/// Clones share both connections and the delivery cursors; they are safe for
/// a background watching thread and foreground commands. A watch never holds
/// the command connection. Open another Client for an independent view.
#[derive(Clone)]
pub struct Client {
    pub session: PathBuf,
    pub incarnation: String,
    /// The authority's name for this view, which the watch connection joins.
    view: String,
    root: PathBuf,
    clock: Clock,
    start: Option<Start>,
    commands: Arc<Mutex<Connection>>,
    watch: Arc<Mutex<Option<Connection>>>,
    /// The watch connection's socket, which another thread may shut down,
    /// and whether the watch is closed for good.
    hangup: Arc<Mutex<(Option<UnixStream>, bool)>>,
    cursors: Arc<Mutex<Cursors>>,
    launch: Option<Arc<Launch>>,
}
/// What this view has seen and applied of the authority's memory.
struct Cursors {
    /// The run the last reply said holds the session.
    run: Option<u64>,
    /// Applied delivery cursor, never advanced by a snapshot.
    returned: u64,
    offered: u64,
    /// The last warning taken from this authority's memory.
    warnings: u64,
    /// This view may claim returned input whose origin is gone.
    claim: bool,
}
impl Cursors {
    fn observe_warnings(&mut self, status: &mut Status) {
        status
            .warnings
            .retain(|(sequence, _)| *sequence > self.warnings);
        if let Some((last, _)) = status.warnings.last() {
            self.warnings = self.warnings.max(*last);
        }
    }
}
/// A profile-selection attachment. Keep this until the actual Client/worker
/// has attached, so registry maintenance cannot discard its validated fold.
pub struct Inspection {
    pub facts: lh_core::projection::Facts,
    client: Client,
}
impl Inspection {
    /// Borrow the retained attachment for revision-checked configuration intent.
    pub fn client(&self) -> &Client {
        &self.client
    }
    /// Keep the same attachment and owner lease after profile selection.
    /// No reconnect, replay, or second view is involved.
    pub fn into_client(mut self, cfg: &Config) -> Result<Client> {
        self.client.configure(cfg)?;
        Ok(self.client)
    }
}
/// Read metadata before choosing a profile, retaining the connection for the
/// eventual configured view. No launch snapshot or recovery claim is needed.
pub fn inspect(path: &Path, sessions: &Path, clock: Clock, start: Start) -> Result<Inspection> {
    let client = Client::connect(path, sessions, None, clock, Some(start), None)?;
    let facts = client.facts().settled()?;
    Ok(Inspection { facts, client })
}

impl Client {
    /// Attach a view, starting the private authority if needed. At 64 control
    /// connections, RuntimeClientLimit refuses before opening a session;
    /// capacity refusal neither retries discovery nor starts another authority.
    pub fn open(
        cfg: &Config,
        path: &Path,
        sessions: &Path,
        name: Option<&str>,
        clock: Clock,
        start: Start,
    ) -> Result<Self> {
        let launch = Some(Arc::new(Launch::capture(cfg)?));
        Self::connect(path, sessions, name, clock, Some(start), launch)
    }
    /// Attach only to an already resident session in this build's live private
    /// authority. Never capture configuration, start a process, create a file,
    /// load a historical owner, or claim returned input. Configure explicitly
    /// before submitting work; passive controls need no launch environment.
    pub fn attach(path: &Path, sessions: &Path, clock: Clock) -> Result<Self> {
        Self::connect(path, sessions, None, clock, None, None)
    }
    fn connect(
        path: &Path,
        sessions: &Path,
        name: Option<&str>,
        clock: Clock,
        start: Option<Start>,
        launch: Option<Arc<Launch>>,
    ) -> Result<Self> {
        let sessions = match start {
            Some(_) => self::sessions(sessions)?,
            None => {
                let path = fs::canonicalize(sessions)?;
                Directory::open(&path)?;
                path
            }
        };
        let root = sessions.parent().ok_or(Error::new("InvalidPath"))?;
        // An attachment needs a resident owner, not a log: a new session a
        // view holds has none yet.
        let session = canonical(path)?;
        let mut connection = match start {
            Some(start) => connect(root, &clock, start)?,
            None => existing(root)?,
        };
        let incarnation = connection.incarnation.clone();
        let action = match start {
            Some(_) => Action::Open {
                path: session.as_os_str().as_bytes().into(),
                sessions: sessions.as_os_str().as_bytes().into(),
                name: name.map(str::to_owned),
            },
            None => Action::Attach {
                path: session.as_os_str().as_bytes().into(),
                sessions: sessions.as_os_str().as_bytes().into(),
            },
        };
        let Reply::Opened { busy, view } = connection.call(action)? else {
            return Err(Error::new(Error::RUNTIME_PROTOCOL));
        };
        Ok(Self {
            session,
            incarnation,
            view,
            root: root.to_owned(),
            clock,
            start,
            commands: Arc::new(Mutex::new(connection)),
            watch: Arc::new(Mutex::new(None)),
            hangup: Arc::new(Mutex::new((None, false))),
            cursors: Arc::new(Mutex::new(Cursors {
                run: busy,
                returned: 0,
                offered: 0,
                warnings: 0,
                claim: true,
            })),
            launch,
        })
    }
    /// Read only the resident owner's validated projection. This never claims
    /// returned input or creates an admission/acknowledgment. A fenced read the
    /// owner's window no longer holds answers the head that supersedes it: a
    /// refusal is a value here, never an error, and only a fault is `Fatal`.
    pub fn read(&self, request: Read) -> Answer<Owner> {
        match lock(&self.commands).call(Action::Read { request }) {
            Ok(Reply::Read(Owner::Stale(head))) => Answer::Stale(head),
            Ok(Reply::Read(reply)) => Answer::Done(reply),
            Ok(_) => Answer::Fatal(Error::new(Error::RUNTIME_PROTOCOL)),
            Err(error) => Answer::Fatal(error),
        }
    }
    /// Literal fixture records still go through the resident writer's validation.
    #[cfg(any(test, feature = "testing"))]
    pub fn fixture(&self, records: Vec<lh_core::record::Record>) -> Result<Range<u64>> {
        match lock(&self.commands).call(Action::Fixture { records }) {
            Ok(Reply::Settled(Some((start, end)))) => Ok(start..end),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    /// A session's lifetime facts. No fence stands in front of them, so no
    /// window can refuse them: `settled` drops the branch that cannot happen.
    pub fn facts(&self) -> Answer<lh_core::projection::Facts> {
        self.read(Read::Facts).then(|reply| match reply {
            Owner::Facts(facts) => Answer::Done(*facts),
            _ => Answer::Fatal(Error::new(Error::RUNTIME_PROTOCOL)),
        })
    }
    /// The owner's head and facts at one boundary: what a reload folds.
    pub fn seed(&self) -> Answer<lh_core::projection::Start> {
        self.read(Read::Head).then(|reply| match reply {
            Owner::Start(start) => Answer::Done(*start),
            _ => Answer::Fatal(Error::new(Error::RUNTIME_PROTOCOL)),
        })
    }
    pub fn before(&self, revision: [u64; 2], index: u64) -> Answer<lh_core::Head> {
        self.read(Read::Before { revision, index })
            .then(|reply| match reply {
                Owner::Head(head) if head.revision == revision && head.records == index => {
                    Answer::Done(*head)
                }
                _ => Answer::Fatal(Error::new("ProjectionHead")),
            })
    }
    pub fn after(&self, revision: [u64; 2], index: u64) -> Answer<lh_core::Head> {
        self.read(Read::After { revision, index })
            .then(|reply| match reply {
                Owner::Head(head)
                    if head.revision == revision && head.first <= index && head.records > index =>
                {
                    Answer::Done(*head)
                }
                _ => Answer::Fatal(Error::new("ProjectionHead")),
            })
    }
    /// The next bounded step of the session after `cursor`: its records and
    /// the live lines of its run, in the one order the runtime keeps. A
    /// record too large for one reply is assembled from its parts here.
    /// `SessionChanged` when the log no longer goes on from the cursor.
    pub fn follow(&self, cursor: Follow, through: u64) -> Answer<lh_core::projection::Followed> {
        use lh_core::projection::{Assembly, Item};
        let mut assembly = Assembly::default();
        let mut offset = 0;
        loop {
            let mut followed = match ready!(self.read(Read::Follow {
                cursor,
                offset,
                through,
            })) {
                Owner::Followed(followed) => followed,
                _ => return Answer::Fatal(Error::new(Error::RUNTIME_PROTOCOL)),
            };
            let Some(part) = followed.part.take() else {
                return Answer::Done(*followed);
            };
            if part.offset != offset || followed.cursor != cursor {
                return Answer::Fatal(Error::new("SessionChanged"));
            }
            let end = cursor.log + part.offset + part.bytes.len() as u64 + 1;
            offset = part.next.unwrap_or_default();
            let record = match assembly.push(part) {
                Ok(record) => record,
                Err(error) => return Answer::Fatal(error),
            };
            if let Some(record) = record {
                followed.items.push(Item::Record { end, record });
                followed.cursor.log = end;
                followed.more = true;
                return Answer::Done(*followed);
            }
            if offset == 0 {
                return Answer::Fatal(Error::new(Error::RUNTIME_PROTOCOL));
            }
        }
    }
    pub fn live_fragment(
        &self,
        source: lh_core::projection::LiveSource,
        index: u64,
        offset: u64,
    ) -> Answer<lh_core::projection::Fragment> {
        let read = Read::Live {
            source,
            index,
            offset,
        };
        self.fragment(read, (source.revision, index, offset), "ProjectionReply")
    }
    pub fn display_fragment(
        &self,
        revision: [u64; 2],
        index: u64,
        offset: u64,
    ) -> Answer<lh_core::projection::Fragment> {
        let read = Read::Record {
            revision,
            index,
            offset,
        };
        self.fragment(read, (revision, index, offset), "ProjectionReply")
    }
    pub fn display_record(
        &self,
        revision: [u64; 2],
        index: u64,
    ) -> Answer<(lh_core::projection::Source, lh_core::wire::Recorded)> {
        let read = |offset| Read::Record {
            revision,
            index,
            offset,
        };
        self.assemble(revision, index, read)
            .then(|(record, source, _)| Answer::Done((source, record)))
    }
    /// The fragment `read` answers from `at` (revision, index, offset): one
    /// from elsewhere is a crossed stream, `ProjectionFragment`, and any other
    /// reply `other`. Neither is a refusal: a refusal is the owner's, and it
    /// comes back from `read` before this.
    fn fragment(
        &self,
        read: Read,
        at: ([u64; 2], u64, u64),
        other: &'static str,
    ) -> Answer<lh_core::projection::Fragment> {
        self.read(read).then(|reply| match reply {
            Owner::Fragment(part) if (part.revision, part.index, part.offset) == at => {
                Answer::Done(part)
            }
            Owner::Fragment(_) => Answer::Fatal(Error::new("ProjectionFragment")),
            _ => Answer::Fatal(Error::new(other)),
        })
    }
    /// One value whole, assembled from the fragments `read` asks for at each
    /// offset, with its source and encoded size.
    fn assemble<T: DeserializeOwned>(
        &self,
        revision: [u64; 2],
        index: u64,
        read: impl Fn(u64) -> Read,
    ) -> Answer<(T, lh_core::projection::Source, usize)> {
        let mut assembly = lh_core::projection::Assembly::default();
        let mut offset = 0;
        loop {
            let part = ready!(self.fragment(
                read(offset),
                (revision, index, offset),
                Error::RUNTIME_PROTOCOL,
            ));
            let (source, next) = (part.source, part.next);
            let bytes = offset as usize + part.bytes.len();
            let value = match assembly.push(part) {
                Ok(value) => value,
                Err(error) => return Answer::Fatal(error),
            };
            if let Some(value) = value {
                return Answer::Done((value, source, bytes));
            }
            let Some(next) = next else {
                return Answer::Fatal(Error::new("ProjectionFragment"));
            };
            offset = next;
        }
    }
    /// One bounded private message for a read-only streaming transcript.
    /// This shares the editor's checked fragment assembly, not its whole-file
    /// scratch allowance. The captured owner revision fences every fragment.
    pub fn message(
        &self,
        revision: [u64; 2],
        index: u64,
    ) -> Answer<lh_core::conversation::Message> {
        self.message_bytes(revision, index)
            .then(|(message, _)| Answer::Done(message))
    }
    fn message_bytes(
        &self,
        revision: [u64; 2],
        index: u64,
    ) -> Answer<(lh_core::conversation::Message, usize)> {
        let read = |offset| Read::Message {
            revision,
            index,
            offset,
        };
        self.assemble(revision, index, read)
            .then(|(message, _, bytes)| Answer::Done((message, bytes)))
    }
    /// The editor's independent scratch allowance: 64MiB encoded messages,
    /// <=8192 message structures. Released with the modal, never at-rest view
    /// state. Refuse overflow explicitly; no truncated conversation is editable.
    /// A window that moves mid-read is `SessionChanged`, as it is for every
    /// other write intent: the editor edits the list the user asked for.
    pub fn conversation(
        &self,
        facts: &lh_core::projection::Facts,
    ) -> Answer<Vec<lh_core::conversation::Message>> {
        if facts.messages > 8192 {
            return Answer::Fatal(Error::new("EditorLimit"));
        }
        let mut messages = Vec::with_capacity(facts.messages as usize);
        let mut bytes = 0usize;
        for n in 0..facts.messages {
            let (message, size) = ready!(self.message_bytes(facts.revision, n));
            bytes = match bytes.checked_add(size) {
                Some(bytes) => bytes,
                None => return Answer::Fatal(Error::new("EditorLimit")),
            };
            if bytes > 64 * 1024 * 1024 {
                return Answer::Fatal(Error::new("EditorLimit"));
            }
            messages.push(message);
        }
        let now = match self.facts().settled() {
            Ok(now) => now,
            Err(error) => return Answer::Fatal(error),
        };
        if (now.revision, now.end) != (facts.revision, facts.end) {
            return Answer::Fatal(Error::new("SessionChanged"));
        }
        Answer::Done(messages)
    }
    /// Finite picker metadata, paged by the owner without reading message
    /// bodies. A larger picker is refused, not silently clipped; `/rewind N`
    /// remains available for every authoritative prompt rank.
    pub fn prompts(&self, facts: &lh_core::projection::Facts) -> Answer<Vec<String>> {
        if facts.prompts > 8192 {
            return Answer::Fatal(Error::new("PickerLimit"));
        }
        let mut labels = Vec::with_capacity(facts.prompts as usize);
        let mut before = facts.prompts;
        while before > 0 {
            let page = match ready!(self.read(Read::Prompts {
                revision: facts.revision,
                total: facts.prompts,
                before,
            })) {
                Owner::Prompts(page) => page,
                _ => return Answer::Fatal(Error::new(Error::RUNTIME_PROTOCOL)),
            };
            if page.total != facts.prompts
                || page.first != labels.len() as u64
                || page.labels.is_empty()
                || page.labels.len() > 128
                || page.labels.iter().any(|label| label.len() > 260)
                || page.next
                    != before
                        .checked_sub(page.labels.len() as u64)
                        .filter(|n| *n > 0)
            {
                return Answer::Fatal(Error::new("ProjectionReply"));
            }
            labels.extend(page.labels);
            before = page.next.unwrap_or(0);
        }
        Answer::Done(labels)
    }
    /// Resident descendant facts from this same registry. Missing/nonresident
    /// children are explicitly unavailable; this never starts a second fold.
    pub fn child_facts(&self, names: &[String]) -> Answer<lh_core::projection::Facts> {
        match lock(&self.commands).call(Action::ChildFacts {
            names: names.to_vec(),
        }) {
            Ok(Reply::Read(Owner::Stale(head))) => Answer::Stale(head),
            Ok(Reply::Read(Owner::Facts(facts))) => Answer::Done(*facts),
            Ok(_) => Answer::Fatal(Error::new(Error::RUNTIME_PROTOCOL)),
            Err(error) => Answer::Fatal(error),
        }
    }
    /// Private editor/configuration context from the existing owner, never
    /// an independent journal fold. It is read at the window's order, which a
    /// frame rewrite leaves alone: only an edit moves it.
    pub fn frame(&self, revision: [u64; 2]) -> Answer<Option<lh_core::record::Frame>> {
        let read = |offset| Read::Frame { revision, offset };
        self.assemble(revision, 0, read)
            .then(|(frame, _, _)| Answer::Done(frame))
    }
    /// A private preview of a frame against the owner's current fold. It names
    /// no position, so a window that moved is not a refusal: the owner answers
    /// what the frame would do now. It never materializes a History here, opens
    /// a second journal, or validates media against another fold.
    pub fn preview(
        &self,
        frame: lh_core::record::Frame,
        cost: Option<lh_core::usage::Cost>,
        media: &[lh_core::media::Kind],
    ) -> Answer<lh_core::projection::Preview> {
        match self.upload(
            None,
            &Change::Preview {
                frame: Box::new(frame),
                cost,
                media: media.to_vec(),
            },
        ) {
            Ok(Reply::Read(Owner::Preview(preview))) => Answer::Done(preview),
            Ok(_) => Answer::Fatal(Error::new(Error::RUNTIME_PROTOCOL)),
            Err(error) => Answer::Fatal(error),
        }
    }
    /// One auxiliary read against the owner's current window: a refusal
    /// because another client moved it re-reads the facts and asks once more,
    /// with the facts it asked on. Only an auxiliary asks this way; a replay's
    /// own reads are the ones a host reseeds from the head it is given.
    pub fn retry<T>(
        &self,
        mut ask: impl FnMut(&lh_core::projection::Facts) -> Answer<T>,
    ) -> Result<(lh_core::projection::Facts, Answer<T>)> {
        let mut facts = self.facts().settled()?;
        let mut answer = ask(&facts);
        if let Answer::Stale(_) = answer {
            facts = self.facts().settled()?;
            answer = ask(&facts);
        }
        Ok((facts, answer))
    }
    /// Refresh this view's next idle launch only. Running/queued work keeps
    /// the environment in which it was admitted.
    pub fn configure(&mut self, cfg: &Config) -> Result<()> {
        self.launch = Some(Arc::new(Launch::capture(cfg)?));
        Ok(())
    }
    /// The environment this view's next idle launch carries, for tests.
    #[cfg(any(test, feature = "testing"))]
    pub fn launch(&self) -> &Arc<Launch> {
        self.launch.as_ref().expect("configured client")
    }
    /// Current runtime activity, with a foreign-writer fallback when this
    /// owner's locked inode was replaced. Never reloads or claims input.
    pub fn activity(&self) -> Result<bool> {
        match lock(&self.commands).call(Action::Activity {
            paths: vec![self.session.as_os_str().as_bytes().to_vec()],
        })? {
            Reply::Activity(busy) if busy.len() == 1 => Ok(busy[0]),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    pub fn busy(&self) -> bool {
        self.current_run().is_some()
    }
    pub fn current_run(&self) -> Option<u64> {
        lock(&self.cursors).run
    }
    /// `RuntimeIncarnation` unless this is the authority a view observed.
    pub fn target(&self, incarnation: &str) -> Result<()> {
        match self.incarnation == incarnation {
            true => Ok(()),
            false => Err(Error::new("RuntimeIncarnation")),
        }
    }
    /// Admit work: see [`Admit`]. Refusal never retries or queues into a
    /// successor run.
    pub fn admit(&self, admit: Admit) -> Result<Admission> {
        self.admit_report(admit)?.into_result()
    }
    /// Like `admit`, but preserve an original preflight completion without
    /// pretending that unaccepted input has a receipt.
    pub fn admit_report(&self, admit: Admit) -> Result<AdmitReply> {
        let key = admission_key()?;
        if !lh_core::input::valid_client(&key.client) || key.id == 0 {
            return Err(Error::new("InvalidInputIdentity"));
        }
        valid_task(&admit.task)?;
        if admit
            .name
            .as_deref()
            .is_some_and(|name| !admit.scripted || !lh_core::text::valid_label(name))
        {
            return Err(Error::new("InvalidSettings"));
        }
        let launch = self
            .launch
            .as_ref()
            .ok_or(Error::new("MissingConfiguration"))?;
        let mut connection = lock(&self.commands);
        let returned = {
            let mut cursors = lock(&self.cursors);
            // A script reads its own output; it never receives another's.
            cursors.claim &= !admit.scripted;
            cursors.returned
        };
        let prompt = matches!(admit.task, Task::Prompt(_));
        let reply = connection.call(Action::Admit {
            key: key.clone(),
            admit,
            returned,
            launch: Box::new((**launch).clone()),
        })?;
        match reply {
            Reply::Admitted(admission) => {
                if admission.receipt.is_some() != prompt
                    || admission.receipt.as_ref().is_some_and(|receipt| {
                        receipt.input == 0 || receipt.client != key.client || receipt.id != key.id
                    })
                {
                    return Err(Error::new(Error::RUNTIME_PROTOCOL));
                }
                lock(&self.cursors).run = Some(admission.run);
                Ok(AdmitReply::Admitted(admission))
            }
            Reply::Refused(failure) => {
                lock(&self.cursors).run = None;
                Ok(AdmitReply::Refused(failure))
            }
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    /// Ask for everything no file holds: the run, the prompts waiting, the
    /// approvals. Whole every time, so a late view catches up with one call.
    /// `claim` says a client is reading this view: only then is an input
    /// whose origin is gone offered here, rather than left recoverable.
    pub fn status(&self, claim: bool) -> Result<Status> {
        let mut connection = lock(&self.commands);
        let (returned, warnings, claim) = self.cursors(claim);
        let reply = connection.call(Action::Status {
            returned,
            warnings,
            claim,
        })?;
        drop(connection);
        let Reply::Status(mut status) = reply else {
            return Err(Error::new(Error::RUNTIME_PROTOCOL));
        };
        self.observe_status(&mut status);
        Ok(status)
    }
    /// The session's status once its version passes `since`, or after
    /// [`WATCH`] with the same version. It waits on its own connection, so
    /// commands go on meanwhile. Adapters observe deferred replies themselves.
    #[cfg(any(test, feature = "testing"))]
    pub fn watch(&self, since: u64, claim: bool) -> Result<(u64, Status)> {
        let (version, mut status) = self.watch_deferred(since, claim)?;
        self.observe_status(&mut status);
        Ok((version, status))
    }
    /// Read a watch reply without changing any shared delivery cursor, offer,
    /// or observed run. All transport locks are released before returning.
    /// A serialized adapter must validate its exact attachment/incarnation,
    /// then observe warnings for a discarded reply or the full accepted status.
    /// Native warning replay retains only the latest 256 warnings: if overflow
    /// retires a delayed warning before another status advances the cursor,
    /// delivery of that older decoded copy is not guaranteed.
    pub fn watch_deferred(&self, since: u64, claim: bool) -> Result<(u64, Status)> {
        let mut slot = lock(&self.watch);
        if slot.is_none() {
            let mut connection = match self.start {
                Some(start) => connect(&self.root, &self.clock, start)?,
                None => existing(&self.root)?,
            };
            if connection.incarnation != self.incarnation {
                return Err(Error::new("RuntimeIncarnation"));
            }
            let Reply::Joined = connection.call(Action::Join {
                view: self.view.clone(),
            })?
            else {
                return Err(Error::new(Error::RUNTIME_PROTOCOL));
            };
            let mut hangup = lock(&self.hangup);
            if hangup.1 {
                return Err(Error::new(Error::RUNTIME_DISCONNECTED));
            }
            hangup.0 = Some(connection.stream.try_clone()?);
            drop(hangup);
            *slot = Some(connection);
        }
        let connection = slot.as_mut().expect("joined watch");
        let (returned, warnings, claim) = self.cursors(claim);
        let reply = connection.exchange(
            Action::Watch {
                since,
                returned,
                warnings,
                claim,
            },
            WATCH + WAIT,
        );
        if reply.is_err() {
            self.drop_watch(&mut slot);
        }
        let Reply::Changed { version, status } = reply? else {
            return Err(Error::new(Error::RUNTIME_PROTOCOL));
        };
        drop(slot);
        Ok((version, status))
    }
    /// Follow on the command socket itself, for a synchronous one-shot caller.
    /// A signal/deadline wakes the server's wait with a FIFO Wake command; its
    /// reply is drained before another command. No second socket or retry.
    /// Do not call concurrently with another command on this same Client.
    pub fn watch_serial(
        &self,
        since: u64,
        claim: bool,
        wake: &Wake,
        wait: Duration,
    ) -> Result<(u64, Status)> {
        let (returned, warnings, claim) = self.cursors(claim);
        let reply = lock(&self.commands).watch_serial(
            Action::Watch {
                since,
                returned,
                warnings,
                claim,
            },
            wake,
            wait,
        )?;
        let Reply::Changed {
            version,
            mut status,
        } = reply
        else {
            return Err(Error::new(Error::RUNTIME_PROTOCOL));
        };
        self.observe_status(&mut status);
        Ok((version, status))
    }
    /// Detach a watch connection whose exchange failed: the socket and the
    /// dup another thread may shut down go together.
    fn drop_watch(&self, watch: &mut Option<Connection>) {
        *watch = None;
        lock(&self.hangup).0 = None;
    }
    /// End this view's watch for good, without asking the runtime: one that
    /// waits returns an error at once, and none starts again.
    pub fn close_watch(&self) {
        let mut hangup = lock(&self.hangup);
        hangup.1 = true;
        if let Some(stream) = hangup.0.take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
    /// This view with a watch connection of its own, for one more reader
    /// that waits independently and may be closed alone.
    pub fn watcher(&self) -> Self {
        Self {
            watch: Arc::new(Mutex::new(None)),
            hangup: Arc::new(Mutex::new((None, false))),
            ..self.clone()
        }
    }
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.commands, &other.commands)
    }
    /// Tell every view of the session that it changed in a way the runtime
    /// did not make, such as this view's own write to the log: each watch
    /// waiting is answered now, and the next one at once.
    pub fn wake(&self) -> Result<()> {
        match lock(&self.commands).call(Action::Wake)? {
            Reply::Accepted(_) => Ok(()),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    fn cursors(&self, claim: bool) -> (u64, u64, bool) {
        let cursors = lock(&self.cursors);
        (cursors.returned, cursors.warnings, claim && cursors.claim)
    }
    /// Observe a fresh accepted status for this exact attached Client. This
    /// filters warnings and updates the offered generation/observed run, but
    /// never acknowledges returned input. A deferred caller must validate
    /// attachment, incarnation and status freshness before calling; obsolete
    /// replies use `observe_warnings` instead. No I/O or transport lock is held.
    pub fn observe_status(&self, status: &mut Status) {
        let mut cursors = lock(&self.cursors);
        // An observation is not application. Repeat the frozen offer until
        // the foreground acknowledges it, even after a dropped channel send.
        if let Some(first) = status.returned.first() {
            cursors.offered = first.sequence;
        }
        cursors.observe_warnings(status);
        cursors.run = status.busy;
    }
    /// Consume only warnings from a deferred reply of this exact Client and
    /// incarnation, under the adapter's application lock. Preserve the current
    /// run, offered generation and ACK cursor when rejecting obsolete facts.
    /// Client remains the sole upstream warning deduplication owner.
    pub fn observe_warnings(&self, status: &mut Status) {
        lock(&self.cursors).observe_warnings(status);
    }
    /// Opt an application-capable terminal into recovery. Passive readers
    /// and the legacy browser adapter never call this operation.
    pub fn receive(&self) -> Result<()> {
        match lock(&self.commands).call(Action::Receive)? {
            Reply::Accepted(true) => Ok(()),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    /// Acknowledge exactly one completely applied frozen generation. Merely
    /// observing or writing a socket frame is not application. Retry after
    /// lost replies; the durable receipt, not this generation, deduplicates UI.
    pub fn acknowledge(&self, through: u64) -> Result<()> {
        let mut connection = lock(&self.commands);
        if through != 0 && through != lock(&self.cursors).offered {
            return Err(Error::new("RuntimeCursor"));
        }
        match connection.call(Action::Acknowledge { through })? {
            Reply::Accepted(_) => {
                if through != 0 {
                    lock(&self.cursors).returned = through;
                }
                Ok(())
            }
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    /// Accept changed settings without waiting for a running turn's log lock.
    /// Idle, the owner writes them now and answers the log range it wrote, so
    /// a view marks exactly its own change seen; busy, they wait for the run.
    pub fn settle(
        &self,
        base: Option<&Settings>,
        now: &Settings,
        effort: Option<Effort>,
    ) -> Result<Option<Range<u64>>> {
        let mut connection = lock(&self.commands);
        let expected = lock(&self.cursors).run;
        match connection.call(Action::Settle {
            expected,
            base: base.cloned(),
            now: now.clone(),
            effort,
        })? {
            Reply::Settled(written) => Ok(written.map(|(start, end)| start..end)),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    /// Apply an explicitly chosen whole frame at the exact preview boundary.
    /// Busy effort-only patches still use `settle`; whole frames never defer.
    pub fn apply_configuration(
        &self,
        facts: &lh_core::projection::Facts,
        base: Option<&Settings>,
        now: &Settings,
        cfg: &Config,
        draft: FrameDraft,
    ) -> Result<Option<Range<u64>>> {
        match self.upload(
            Some(facts),
            &Change::Frame {
                base: base.cloned(),
                now: now.clone(),
                launch: Box::new(Launch::capture(cfg)?),
                draft,
            },
        )? {
            Reply::Settled(written) => Ok(written.map(|(start, end)| start..end)),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    /// Upload an Edit through the same finite decoder as frame changes and
    /// private previews. A disconnect or failed part drops all staging.
    pub fn edit(
        &self,
        facts: &lh_core::projection::Facts,
        entries: Option<Vec<EditEntry>>,
        instructions: Option<String>,
    ) -> Result<Range<u64>> {
        match self.upload(
            Some(facts),
            &Change::Edit {
                entries,
                instructions,
            },
        )? {
            Reply::Settled(Some((start, end))) => Ok(start..end),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    /// Stages `change` through the one bounded decoder. `facts` label every part
    /// with the display position the change addresses, and the owner refuses an
    /// Edit or a Frame whose position moved; `None` labels a change that
    /// addresses none, which is only a preview.
    fn upload(&self, facts: Option<&lh_core::projection::Facts>, change: &Change) -> Result<Reply> {
        let (revision, index, source) = match facts {
            Some(facts) => (
                facts.revision,
                facts.messages,
                lh_core::projection::Source {
                    start: 0,
                    end: facts.end,
                    slot: 0,
                },
            ),
            None => ([0, 0], 0, lh_core::projection::Source::default()),
        };
        let bytes = json::encode(change, lh_core::projection::ASSEMBLY_BYTES)?;
        let mut connection = lock(&self.commands);
        for (n, chunk) in bytes
            .chunks(lh_core::projection::FRAGMENT_BYTES)
            .enumerate()
        {
            let offset = n * lh_core::projection::FRAGMENT_BYTES;
            let end = offset + chunk.len();
            let next = (end < bytes.len()).then_some(end as u64);
            let reply = connection.call(Action::Write {
                fragment: lh_core::projection::Fragment {
                    revision,
                    index,
                    source,
                    offset: offset as u64,
                    bytes: chunk.to_vec(),
                    next,
                },
            })?;
            match (next, reply) {
                (Some(_), Reply::Accepted(true)) => {}
                (None, reply) => return Ok(reply),
                _ => return Err(Error::new(Error::RUNTIME_PROTOCOL)),
            }
        }
        Err(Error::new(Error::RUNTIME_PROTOCOL))
    }
    /// Checked rewind on the sole owner, returning only the first dropped
    /// prompt and the durable edit range, not a cloned conversation.
    pub fn rewind(&self, seen: u64, count: usize) -> Result<(Range<u64>, String)> {
        match lock(&self.commands).call(Action::Rewind { seen, count })? {
            Reply::Rewound { start, end, prompt } => Ok((start..end, prompt)),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    /// One exact question, never a newer run or a retried answer.
    pub fn answer(&self, run: u64, id: u64, approval: Approval) -> Result<bool> {
        match lock(&self.commands).call(Action::Answer { run, id, approval })? {
            Reply::Accepted(accepted) => Ok(accepted),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    pub fn send_now(&self, run: u64) -> Result<bool> {
        match lock(&self.commands).call(Action::SendNow { run })? {
            Reply::Accepted(accepted) => Ok(accepted),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    pub fn stop(&self, run: u64) -> Result<Stop> {
        match lock(&self.commands).call(Action::Stop { run })? {
            Reply::Stop(stop) => Ok(stop),
            _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
}

/// Fault injection for tests: no production call breaks a connection.
#[cfg(any(test, feature = "testing"))]
impl Client {
    /// Discard the next successful admission reply after receiving it,
    /// reporting the same ambiguity as a reply lost after the command write.
    pub fn lose_next_admission_reply(&self) {
        lock(&self.commands).lose_admission_reply = true;
    }
}

// Paths and variables use Unix bytes, not lossy UTF-8. These are private
// transport data and are never included in diagnostics or spawn arguments.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Launch {
    pub config: Vec<u8>,
    pub snapshot: crate::config::Snapshot,
    pub profile: String,
    pub model: String,
    /// The effort chosen over the profile's; the profile's own is in the
    /// snapshot.
    pub effort: Option<Effort>,
    pub variables: Vec<(Vec<u8>, Vec<u8>)>,
    /// The shell a new session starts with, as the view chose it.
    pub shell: Option<lh_core::argv::Argv>,
    /// `--auto`, which belongs to the submitting process, not the file.
    pub auto: bool,
}
impl Launch {
    pub fn capture(cfg: &Config) -> Result<Self> {
        let launch = Self {
            config: cfg.path.as_os_str().as_bytes().into(),
            snapshot: cfg.snapshot(),
            profile: cfg.name.clone(),
            model: cfg.profile.model.clone(),
            effort: cfg.effort,
            auto: cfg.auto,
            variables: cfg
                .variables
                .iter()
                .map(|(key, value)| (key.as_bytes().into(), value.as_bytes().into()))
                .collect(),
            shell: cfg.shell.clone(),
        };
        launch.validate()?;
        Ok(launch)
    }
    pub fn validate(&self) -> Result<()> {
        self.snapshot.validate()?;
        let path = |bytes: &[u8]| {
            !bytes.is_empty() && bytes.len() <= 4096 && !bytes.contains(&0) && bytes[0] == b'/'
        };
        let shell = self
            .shell
            .as_ref()
            .is_none_or(|shell| shell.shell().is_ok());
        if !path(&self.config)
            || !shell
            || !lh_core::text::valid(&self.profile, 128)
            || !lh_core::text::valid(&self.model, 256)
            || self.variables.len() > 4096
        {
            return Err(Error::new("RuntimeEnvironmentLimit"));
        }
        let mut names = std::collections::BTreeSet::new();
        let mut bytes = 0usize;
        for (key, value) in &self.variables {
            bytes = bytes.saturating_add(key.len()).saturating_add(value.len());
            if key.is_empty()
                || key.contains(&0)
                || key.contains(&b'=')
                || value.contains(&0)
                || bytes > lh_core::conversation::PROMPT_LIMIT
                || !names.insert(key)
            {
                return Err(Error::new("RuntimeEnvironmentLimit"));
            }
        }
        Ok(())
    }
    pub fn load(&self) -> Result<Config> {
        self.validate()?;
        let path = PathBuf::from(OsString::from_vec(self.config.clone()));
        let variables = Arc::new(Variables::new(
            self.variables
                .iter()
                .map(|(key, value)| {
                    (
                        OsString::from_vec(key.clone()),
                        OsString::from_vec(value.clone()),
                    )
                })
                .collect(),
        ));
        let mut cfg = Config::restore(&path, &self.profile, self.snapshot.clone(), variables)?;
        cfg.shell.clone_from(&self.shell);
        cfg.profile.model.clone_from(&self.model);
        cfg.effort = self.effort;
        cfg.auto = self.auto;
        Ok(cfg)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub incarnation: String,
    /// The admission's name, handed back in its receipt so a view can match
    /// the input it sent to the input that came back.
    pub id: u64,
    pub action: Action,
}
/// Private modal payloads share one 64KiB fragment/16MiB Assembly path. A large
/// legal frame or Edit never needs an oversized 8MiB transport frame.
#[derive(Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Change {
    Frame {
        base: Option<Settings>,
        now: Settings,
        launch: Box<Launch>,
        draft: FrameDraft,
    },
    Edit {
        entries: Option<Vec<EditEntry>>,
        instructions: Option<String>,
    },
    Preview {
        frame: Box<lh_core::record::Frame>,
        cost: Option<lh_core::usage::Cost>,
        media: Vec<lh_core::media::Kind>,
    },
}
/// Private editor positions in the captured context, resolved to durable
/// sources by the owner before a log edit is written.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EditEntry {
    Keep(usize),
    New(Box<lh_core::conversation::Message>),
}

/// A completed private editor value, never a second History.
pub struct Edit {
    pub revision: [u64; 2],
    pub end: u64,
    pub messages: u64,
    pub entries: Option<Vec<EditEntry>>,
    pub instructions: Option<String>,
}
/// An explicit frame intent, applied by the owner over its resident frame.
/// Native views use the same value only to ask for a cost preview.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrameDraft {
    pub whole: bool,
    pub effort: Option<Effort>,
    pub instructions: Option<String>,
}
impl FrameDraft {
    pub fn pending(&self) -> bool {
        self.whole || self.effort.is_some() || self.instructions.is_some()
    }
    pub fn frame(
        &self,
        cfg: &Config,
        used_mcp: bool,
        used_agent: bool,
        old: Option<lh_core::record::Frame>,
    ) -> lh_core::record::Frame {
        let mut frame = match (old, self.whole) {
            (Some(frame), false) => frame,
            _ => lh_config::settings::frame_with_tools(cfg, used_mcp, used_agent),
        };
        if let Some(effort) = self.effort {
            frame.effort = Some(effort);
        }
        if let Some(instructions) = &self.instructions {
            frame.instructions.clone_from(instructions);
        }
        frame
    }
}
/// A private frame write correlated with the fold that supplied its tool facts
/// and preview. Concurrent appends/settings/edits all invalidate this boundary.
pub struct Reframe {
    pub revision: [u64; 2],
    pub end: u64,
    pub base: Option<Settings>,
    pub now: Settings,
    pub launch: Launch,
    pub draft: FrameDraft,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    #[cfg(any(test, feature = "testing"))]
    Fixture {
        records: Vec<lh_core::record::Record>,
    },
    /// Bounded metadata only: no Open, owner allocation, delivery claim or fold.
    Activity {
        paths: Vec<Vec<u8>>,
    },
    Receive,
    ChildFacts {
        names: Vec<String>,
    },
    Read {
        request: lh_core::projection::Read,
    },
    /// Resident-only, non-creating attachment for passive local controls.
    Attach {
        path: Vec<u8>,
        sessions: Vec<u8>,
    },
    Open {
        path: Vec<u8>,
        sessions: Vec<u8>,
        name: Option<String>,
    },
    /// Make this connection a second one of the view `Open` named: its watch.
    Join {
        view: String,
    },
    Admit {
        key: lh_core::input::Key,
        admit: Admit,
        /// The delivery cursor this view applied, acknowledged first.
        returned: u64,
        launch: Box<Launch>,
    },
    /// The whole of what no file holds: a view that joined late reads the
    /// reply and the turn's live lines, and asks this once.
    Status {
        returned: u64,
        warnings: u64,
        /// This view is a live recipient: an input whose origin is gone is
        /// its to recover. A view no client is reading does not claim one.
        claim: bool,
    },
    /// `Status` once the session's version passes `since`.
    Watch {
        since: u64,
        returned: u64,
        warnings: u64,
        claim: bool,
    },
    Acknowledge {
        through: u64,
    },
    /// Answer this view's watch now, or its next one if none waits: a view
    /// that stops watching, or wants a fresh status, says so without a change.
    Wake,
    Write {
        fragment: lh_core::projection::Fragment,
    },
    Rewind {
        seen: u64,
        count: usize,
    },
    Settle {
        expected: Option<u64>,
        base: Option<Settings>,
        now: Settings,
        effort: Option<Effort>,
    },
    Answer {
        run: u64,
        id: u64,
        approval: Approval,
    },
    Stop {
        run: u64,
    },
    SendNow {
        run: u64,
    },
}
#[allow(clippy::large_enum_variant)]
#[derive(Serialize, Deserialize)]
#[serde(
    tag = "reply",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Reply {
    Activity(Vec<bool>),
    Read(lh_core::projection::Reply),
    Opened {
        busy: Option<u64>,
        view: String,
    },
    Joined,
    Admitted(Admission),
    Refused(Box<Failure>),
    Status(Status),
    Changed {
        version: u64,
        status: Status,
    },
    /// The log range an idle settle wrote, if it wrote.
    Settled(Option<(u64, u64)>),
    Rewound {
        start: u64,
        end: u64,
        prompt: String,
    },
    Stop(Stop),
    Accepted(bool),
    Failed(Error),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub path: Vec<u8>,
    pub digest: [u8; 32],
}
impl Identity {
    pub fn current() -> Result<Self> {
        static CURRENT: OnceLock<Identity> = OnceLock::new();
        if let Some(identity) = CURRENT.get() {
            return Ok(identity.clone());
        }
        let path = std::env::current_exe()?;
        // A debug build can be hundreds of MiB: its digest is streamed, never held.
        let identity = Self {
            digest: file::sha256_reader(File::open(&path)?)?,
            path: path.as_os_str().as_bytes().into(),
        };
        let _ = CURRENT.set(identity.clone());
        Ok(identity)
    }
    /// One runtime name per build. A newer build therefore starts beside an
    /// older one that still holds views, instead of being refused by it.
    fn tag(&self) -> String {
        lh_core::digest::hex(&self.digest[..6])
    }
    pub fn socket_name(&self) -> String {
        format!("runtime-{}.sock", self.tag())
    }
    pub fn lock_name(&self) -> String {
        format!("runtime-{}.lock", self.tag())
    }
    /// Where a runtime that panicked says where.
    pub fn panic_name(&self) -> String {
        format!("runtime-{}.panic", self.tag())
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Greeting {
    pub executable: Identity,
    pub incarnation: String,
}
/// Capacity is reported before the client sends its greeting. This lets an
/// overflow connection receive its refusal even if the server closes at once,
/// without consuming unverified input or exposing executable provenance.
#[derive(Serialize, Deserialize)]
#[serde(
    tag = "status",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum GreetingReply {
    Continue,
    Ready(Greeting),
    Refused(String),
}
fn greeting_reply(stream: &mut UnixStream) -> Result<GreetingReply> {
    match read(stream, WAIT)? {
        GreetingReply::Refused(name) => Err(remote_error(name)),
        reply => Ok(reply),
    }
}
pub fn matches(greeting: &Greeting, executable: &Identity) -> Result<()> {
    // Paths remain provenance, not executable identity: a symlinked launch
    // of the same bytes must attach to the same authority.
    if greeting.executable.digest != executable.digest {
        return Err(Error::new(Error::RUNTIME_IDENTITY));
    }
    Ok(())
}

/// One socket to the authority, after its greeting.
pub struct Connection {
    stream: UnixStream,
    incarnation: String,
    id: u64,
    broken: bool,
    #[cfg(any(test, feature = "testing"))]
    lose_admission_reply: bool,
}
impl Connection {
    pub fn call(&mut self, action: Action) -> Result<Reply> {
        self.exchange(action, WAIT)
    }
    fn command(&mut self, action: Action) -> Result<Vec<u8>> {
        if self.broken {
            return Err(Error::new(Error::RUNTIME_DISCONNECTED));
        }
        let id = self
            .id
            .checked_add(1)
            .ok_or(Error::new(Error::RUNTIME_PROTOCOL))?;
        let bytes = json::encode(
            &Command {
                incarnation: self.incarnation.clone(),
                id,
                action,
            },
            FRAME,
        )?;
        self.id = id;
        Ok(bytes)
    }
    fn watch_serial(&mut self, action: Action, wake: &Wake, wait: Duration) -> Result<Reply> {
        let bytes = self.command(action)?;
        let exchange = (|| -> Result<Reply> {
            write(&mut self.stream, &bytes)?;
            let clock = Clock::default();
            let end = clock.now() + wait.min(WATCH + WAIT);
            let interrupted = loop {
                let left = end.saturating_duration_since(clock.now());
                if left.is_zero() {
                    break true;
                }
                if wake.wait(Some(self.stream.as_raw_fd()), Some(left)) {
                    break false;
                }
                if crate::cancel::CANCELLED.load(Ordering::Acquire) {
                    break true;
                }
            };
            if interrupted {
                let bytes = self.command(Action::Wake)?;
                write(&mut self.stream, &bytes)?;
            }
            let reply = read(&mut self.stream, WAIT)?;
            if interrupted && !matches!(read::<Reply>(&mut self.stream, WAIT)?, Reply::Accepted(_))
            {
                return Err(Error::new(Error::RUNTIME_PROTOCOL));
            }
            Ok(reply)
        })();
        self.result(exchange)
    }
    /// Send one command and read its reply within `wait`.
    fn exchange(&mut self, action: Action, wait: Duration) -> Result<Reply> {
        #[cfg(any(test, feature = "testing"))]
        let lose_reply = self.lose_admission_reply && matches!(&action, Action::Admit { .. });
        let bytes = self.command(action)?;
        // From the first attempted write onwards, failure says nothing about
        // whether the command was admitted. Never reconnect/resubmit here.
        let mut exchange = || -> Result<Reply> {
            write(&mut self.stream, &bytes)?;
            read(&mut self.stream, wait)
        };
        let reply = exchange();
        #[cfg(any(test, feature = "testing"))]
        if lose_reply && matches!(&reply, Ok(Reply::Admitted(_))) {
            self.lose_admission_reply = false;
            return self.result(Err(Error::new(Error::RUNTIME_EOF)));
        }
        self.result(reply)
    }
    fn result(&mut self, reply: Result<Reply>) -> Result<Reply> {
        let reply = match reply {
            Ok(reply) => reply,
            Err(_) => {
                self.broken = true;
                return Err(Error::new(Error::RUNTIME_AMBIGUOUS));
            }
        };
        match reply {
            Reply::Failed(error) => Err(error),
            reply => Ok(reply),
        }
    }
}

/// The error an authority named; a name that is no name is a protocol fault.
pub fn remote_error(name: String) -> Error {
    Error::new(lh_core::error::intern(&name).unwrap_or(Error::RUNTIME_PROTOCOL))
}

pub fn sessions(path: &Path) -> Result<PathBuf> {
    file::create_dir(path)?;
    let path = fs::canonicalize(path)?;
    Directory::open(&path)?;
    Ok(path)
}
/// Resolve all existing ancestors, including symlink aliases, without
/// creating a session or taking its log lock while a view is idle.
pub fn canonical(path: &Path) -> Result<PathBuf> {
    let absolute = file::absolute(path)?;
    let mut ancestor = absolute.as_path();
    let mut rest = Vec::new();
    loop {
        match fs::canonicalize(ancestor) {
            Ok(mut path) => {
                for part in rest.iter().rev() {
                    path.push(part);
                }
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                rest.push(
                    ancestor
                        .file_name()
                        .ok_or(Error::new("InvalidPath"))?
                        .to_owned(),
                );
                ancestor = ancestor.parent().ok_or(Error::new("InvalidPath"))?;
            }
            Err(error) => return Err(error.into()),
        }
    }
}
pub fn socket(root: &Path, identity: &Identity) -> Result<PathBuf> {
    let path = root.join(identity.socket_name());
    // sockaddr_un.sun_path has 104 bytes on macOS, including its terminator.
    // Reject explicitly, rather than letting bind truncate/alias a pathname.
    if path.as_os_str().as_bytes().len() >= 104 {
        return Err(Error::new("RuntimeSocketPathLimit"));
    }
    Ok(path)
}
/// The socket this build uses under `root`, for tests that assert leftovers.
#[cfg(any(test, feature = "testing"))]
pub fn socket_path(root: &Path) -> Result<PathBuf> {
    socket(root, &Identity::current()?)
}
/// The lock this build's authority holds, for tests that probe it.
#[cfg(any(test, feature = "testing"))]
pub fn lock_name() -> String {
    Identity::current().expect("identity").lock_name()
}
/// The authority's socket, when this user owns it at mode 0600; an owned
/// socket not yet narrowed is `RuntimeStarting`.
pub fn check_socket(path: &Path) -> Result<fs::Metadata> {
    let meta = socket::owned(path)?;
    if meta.mode() & 0o7777 != 0o600 {
        // bind creates the reserved owned name before the authority chmods
        // it. The private parent protects that short window; do not connect
        // until 0600, and retry discovery under the existing lock/attempt bound.
        return Err(Error::new("RuntimeStarting"));
    }
    Ok(meta)
}

/// Starts this build's authority under a root, reporting when it exits: the
/// program's own `__runtime` process, or an in-process server in its tests.
pub type Start = fn(&Path, Clock) -> Result<Arc<AtomicBool>>;

pub fn connect(root: &Path, clock: &Clock, start: Start) -> Result<Connection> {
    Directory::open(root)?;
    let identity = Identity::current()?;
    let path = socket(root, &identity)?;
    let mut launched: Option<Arc<AtomicBool>> = None;
    let mut attempts = 0;
    for _ in 0..STARTUP_LOOKS {
        let connected = connect_existing(&path, &identity);
        match connected {
            Ok(connection) => return Ok(connection),
            // Discovery/handshake precedes every command. Retry an exiting
            // authority, never an action with an uncertain acceptance result.
            Err(error) if retry_startup(&error) => {
                if startup_available(root, &identity, launched.as_deref(), attempts)? {
                    launched = Some(start(root, clock.clone())?);
                    attempts += 1;
                }
            }
            Err(error) => return Err(startup_error(error)),
        }
        thread::park_timeout(STARTUP_POLL);
    }
    Err(Error::new("RuntimeStartup"))
}
/// Validate an existing private root and do exactly one discovery handshake.
fn existing(root: &Path) -> Result<Connection> {
    Directory::open(root)?;
    socket::safe_ancestors(root)?;
    let identity = Identity::current()?;
    connect_existing(&socket(root, &identity)?, &identity)
}
/// One discovery handshake, never autostarts and never attaches a session.
fn connect_existing(path: &Path, identity: &Identity) -> Result<Connection> {
    check_socket(path)?;
    let mut stream = socket::connect(path, WAIT)?;
    socket::peer(&stream)?;
    if !matches!(greeting_reply(&mut stream)?, GreetingReply::Continue) {
        return Err(Error::new(Error::RUNTIME_PROTOCOL));
    }
    write(
        &mut stream,
        &json::encode(
            &Greeting {
                executable: identity.clone(),
                incarnation: String::new(),
            },
            4096,
        )?,
    )?;
    let GreetingReply::Ready(greeting) = greeting_reply(&mut stream)? else {
        return Err(Error::new(Error::RUNTIME_PROTOCOL));
    };
    matches(&greeting, identity)?;
    if !valid_incarnation(&greeting.incarnation) {
        return Err(Error::new(Error::RUNTIME_PROTOCOL));
    }
    Ok(Connection {
        stream,
        incarnation: greeting.incarnation,
        id: 0,
        broken: false,
        #[cfg(any(test, feature = "testing"))]
        lose_admission_reply: false,
    })
}

/// Read activity for a bounded inventory without loading any historical owner.
/// Absent owners use flock only for foreign writers. An absent daemon is not
/// started just to display a picker.
pub fn activity(sessions: &Path, paths: &[PathBuf]) -> Result<Vec<bool>> {
    if paths.len() > 128 {
        return Err(Error::new("ProjectionLimit"));
    }
    let root = sessions.parent().ok_or(Error::new("InvalidPath"))?;
    let identity = Identity::current()?;
    let socket = socket(root, &identity)?;
    let mut connection = match connect_existing(&socket, &identity) {
        Ok(connection) => connection,
        Err(error) if retry_startup(&error) => {
            return Ok(paths.iter().map(|p| crate::session::locked(p)).collect());
        }
        Err(error) => return Err(error),
    };
    match connection.call(Action::Activity {
        paths: paths
            .iter()
            .map(|p| p.as_os_str().as_bytes().to_vec())
            .collect(),
    })? {
        Reply::Activity(busy) if busy.len() == paths.len() => Ok(busy),
        _ => Err(Error::new(Error::RUNTIME_PROTOCOL)),
    }
}
/// A startup failure, with the safe next step when another executable answers.
pub fn startup_error(error: Error) -> Error {
    if matches!(
        error.name(),
        Error::RUNTIME_PROTOCOL | Error::RUNTIME_IDENTITY
    ) {
        error.with(Fact::Detail("next", "the runtime named for this build answers as another executable; finish or cancel its work and close its views, or wait for it to exit, then retry; do not delete sockets or locks".into()))
    } else {
        error
    }
}
/// Whether a failure is discovery's, which a view retries: nothing was sent.
pub fn retry_startup(error: &Error) -> bool {
    matches!(
        error.name(),
        "FileNotFound" | "RuntimeEof" | "BrokenPipe" | "RuntimeStarting"
    ) || [libc::ECONNREFUSED, libc::ECONNRESET, libc::EAGAIN]
        .iter()
        .any(|code| error.facts().contains(&Fact::Os(*code)))
}
/// Whether this view may start an authority now: under the attempt bound,
/// its previous child gone, and the authority lock free.
pub fn startup_available(
    root: &Path,
    identity: &Identity,
    previous: Option<&AtomicBool>,
    attempts: usize,
) -> Result<bool> {
    if attempts >= STARTS || previous.is_some_and(|exited| !exited.load(Ordering::Acquire)) {
        return Ok(false);
    }
    // A previous local child must have exited AND no authority may still
    // hold the lock. A competing starter can still win after this probe;
    // the existing flock arbitration makes that harmless.
    let directory = Directory::open(root)?;
    let held = directory.file(&identity.lock_name(), Open::Either)?;
    let free = file::lock(&held)?;
    if free {
        file::unlock(&held);
    }
    Ok(free)
}
/// Only async-signal-safe setsid runs between fork and exec. Setting only
/// a process group would still leave the runtime in the terminal's session.
pub fn detached(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: the child closure calls only POSIX setsid and constructs a raw
    // OS error on failure; it takes no locks and accesses no shared Rust state.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}
/// The program's own detached `__runtime` process: the `Start` of a real
/// view.
pub fn spawn(root: &Path, _clock: Clock) -> Result<Arc<AtomicBool>> {
    use std::process::{Command, Stdio};
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("__runtime")
        .arg("--root")
        .arg(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detached(&mut command);
    let mut child = command.spawn()?;
    let exited = Arc::new(AtomicBool::new(false));
    let done = exited.clone();
    // Reap our child when it exits, without tying authority lifetime to a
    // view. Startup losers also get reaped; there is no service supervisor.
    thread::Builder::new()
        .name("runtime-child".into())
        .spawn(move || {
            if child.wait().is_ok() {
                done.store(true, Ordering::Release);
            }
        })?;
    Ok(exited)
}
pub fn valid_incarnation(value: &str) -> bool {
    value.len() == 43
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn write(stream: &mut UnixStream, bytes: &[u8]) -> Result<()> {
    if bytes.len() > FRAME {
        return Err(Error::new("RuntimeFrameLimit"));
    }
    let clock = Clock::default();
    let end = clock.now() + WAIT;
    let length = (bytes.len() as u32).to_be_bytes();
    for mut part in [&length[..], bytes] {
        while !part.is_empty() {
            let left = end.saturating_duration_since(clock.now());
            if left.is_zero() {
                return Err(Error::new("Timeout"));
            }
            settable(stream.set_write_timeout(Some(left)))?;
            match stream.write(part) {
                Ok(0) => return Err(Error::new(Error::RUNTIME_EOF)),
                Ok(count) => part = &part[count..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}
/// One frame, which must begin and end within `wait`.
pub fn read<T: DeserializeOwned>(stream: &mut UnixStream, wait: Duration) -> Result<T> {
    let bytes = incoming(stream, Some(wait))?.ok_or(Error::new(Error::RUNTIME_EOF))?;
    json::parse(&bytes)
}
/// One frame, or `None` at a clean end, whole within `wait`; with `None` its
/// first byte may wait as long as the peer stays, and the rest then has one
/// absolute [`WAIT`] deadline, so a partial frame never holds a reader.
pub fn incoming(stream: &mut UnixStream, wait: Option<Duration>) -> Result<Option<Vec<u8>>> {
    let clock = Clock::default();
    let mut head = [0; 4];
    let end = wait.map(|wait| clock.now() + wait);
    match exact(stream, &mut head[..1], end) {
        Err(error) if error.name() == Error::RUNTIME_EOF => return Ok(None),
        result => result?,
    }
    let end = Some(end.unwrap_or_else(|| clock.now() + WAIT));
    exact(stream, &mut head[1..], end)?;
    let len = u32::from_be_bytes(head) as usize;
    if len == 0 || len > FRAME {
        return Err(Error::new("RuntimeFrameLimit"));
    }
    let mut bytes = vec![0; len];
    exact(stream, &mut bytes, end)?;
    Ok(Some(bytes))
}
/// macOS refuses a socket timeout once the connection is shut down; the
/// read or write that follows then reports the end itself.
fn settable(result: io::Result<()>) -> Result<()> {
    match result {
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        result => Ok(result?),
    }
}
/// Fills `bytes` with blocking reads, each bounded by what is left of `end`.
fn exact(stream: &mut UnixStream, mut bytes: &mut [u8], end: Option<Instant>) -> Result<()> {
    let clock = Clock::default();
    while !bytes.is_empty() {
        let left = match end {
            Some(end) => {
                let left = end.saturating_duration_since(clock.now());
                if left.is_zero() {
                    return Err(Error::new("Timeout"));
                }
                Some(left)
            }
            None => None,
        };
        settable(stream.set_read_timeout(left))?;
        match stream.read(bytes) {
            Ok(0) => return Err(Error::new(Error::RUNTIME_EOF)),
            Ok(count) => bytes = &mut bytes[count..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(Error::new("Timeout"));
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// A prompt or compaction instruction within the prompt bound, checked
/// before admission on both sides of the socket.
pub fn valid_task(task: &Task) -> Result<()> {
    match task {
        Task::Prompt(text) | Task::Compact(Some(text))
            if !lh_core::text::valid(text, PROMPT_LIMIT) =>
        {
            Err(Error::new("InvalidPrompt"))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_retries_backlog_pressure_not_permission_or_protocol_failures() {
        for errno in [libc::EAGAIN, libc::ECONNREFUSED, libc::ECONNRESET] {
            let error = Error::from(io::Error::from_raw_os_error(errno));
            assert!(retry_startup(&error), "errno {errno}");
        }
        for errno in [libc::EACCES, libc::ENOTCONN, libc::EINPROGRESS] {
            let error = Error::from(io::Error::from_raw_os_error(errno));
            assert!(!retry_startup(&error), "errno {errno}");
        }
        for name in [
            Error::RUNTIME_PROTOCOL,
            Error::RUNTIME_IDENTITY,
            Error::RUNTIME_AMBIGUOUS,
        ] {
            assert!(!retry_startup(&Error::new(name)), "{name}");
        }
    }

    fn client_pair() -> (Client, UnixStream, UnixStream) {
        let (commands, command_peer) = UnixStream::pair().unwrap();
        let (watch, watch_peer) = UnixStream::pair().unwrap();
        let connection = |stream| Connection {
            stream,
            incarnation: "fixture-authority".into(),
            id: 0,
            broken: false,
            lose_admission_reply: false,
        };
        let client = Client {
            session: PathBuf::new(),
            incarnation: "fixture-authority".into(),
            view: "fixture-view".into(),
            root: PathBuf::new(),
            clock: Clock::test(None),
            start: None,
            commands: Arc::new(Mutex::new(connection(commands))),
            watch: Arc::new(Mutex::new(Some(connection(watch)))),
            hangup: Arc::new(Mutex::new((None, false))),
            cursors: Arc::new(Mutex::new(Cursors {
                run: Some(77),
                returned: 5,
                offered: 90,
                warnings: 10,
                claim: true,
            })),
            launch: None,
        };
        (client, command_peer, watch_peer)
    }

    fn cursor_status(run: u64, offered: u64, warnings: &[u64]) -> Status {
        Status {
            status: None,
            incarnation: "fixture-authority".into(),
            warming: Default::default(),
            busy: Some(run),
            seen: Some(9),
            queued: Vec::new(),
            questions: Vec::new(),
            returned: vec![Returned {
                receipt: Receipt {
                    input: 1,
                    client: "0123456789abcdef".into(),
                    id: 1,
                },
                text: "private returned input".into(),
                fenced: true,
                sequence: offered,
            }],
            failure: None,
            ended: None,
            warnings: warnings
                .iter()
                .map(|seq| (*seq, format!("warning {seq} é")))
                .collect(),
            log_failed: false,
        }
    }

    fn delivery_state(client: &Client) -> (Option<u64>, u64, u64, u64, bool) {
        let cursors = lock(&client.cursors);
        (
            cursors.run,
            cursors.offered,
            cursors.returned,
            cursors.warnings,
            cursors.claim,
        )
    }

    fn answer_watch(stream: &mut UnixStream, status: Status) {
        let command: Command = read(stream, lh_testkit::HANG).unwrap();
        assert_eq!(command.incarnation, "fixture-authority");
        assert_eq!(command.id, 1);
        assert!(matches!(
            command.action,
            Action::Watch {
                since: 0,
                returned: 5,
                warnings: 10,
                claim: true,
            }
        ));
        write(
            stream,
            &json::encode(&Reply::Changed { version: 1, status }, FRAME).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn a_failed_watch_exchange_clears_both_slots() {
        let (client, _commands, watch_peer) = client_pair();
        let stream = watch_peer.try_clone().unwrap();
        // The peer is gone, and this dup says so to the exchange: dropping
        // only `watch_peer` would leave its clone keeping the socket open.
        stream.shutdown(std::net::Shutdown::Both).unwrap();
        *lock(&client.hangup) = (Some(stream), false);
        drop(watch_peer);
        assert!(client.watch_deferred(0, true).is_err());
        assert!(client.watch.try_lock().unwrap().is_none());
        assert!(lock(&client.hangup).0.is_none());
    }

    #[test]
    fn close_watch_still_interrupts_a_blocked_exchange() {
        let (client, _commands, mut watch) = client_pair();
        let stream = watch.try_clone().unwrap();
        *lock(&client.hangup) = (Some(stream), false);
        let watcher = client.clone();
        let (ready, waiting) = std::sync::mpsc::channel();
        let owner = thread::spawn(move || {
            let _: Command = read(&mut watch, lh_testkit::HANG).unwrap();
            ready.send(()).unwrap();
            let _ = read::<Reply>(&mut watch, lh_testkit::HANG);
        });
        let reader = thread::spawn(move || watcher.watch_deferred(0, true));
        waiting.recv().unwrap();
        client.close_watch();
        assert!(reader.join().unwrap().is_err());
        owner.join().unwrap();
        assert!(client.watch.try_lock().unwrap().is_none());
    }

    #[test]
    fn deferred_watch_leaves_foreground_warning_run_offer_and_ack_cursors_untouched() {
        let (client, mut commands, mut watch) = client_pair();
        let owner = thread::spawn(move || {
            answer_watch(&mut watch, cursor_status(999, 89, &[11]));
            let command: Command = read(&mut commands, lh_testkit::HANG).unwrap();
            assert!(matches!(
                command.action,
                Action::Status {
                    returned: 5,
                    warnings: 10,
                    claim: false,
                }
            ));
            let reply = Reply::Status(cursor_status(88, 91, &[11, 12]));
            write(&mut commands, &json::encode(&reply, FRAME).unwrap()).unwrap();
        });
        let (version, mut raw) = client.watch_deferred(0, true).unwrap();
        assert_eq!(version, 1);
        assert!(
            client.watch.try_lock().is_ok(),
            "watch mutex must be released"
        );
        assert!(client.commands.try_lock().is_ok());
        assert_eq!(delivery_state(&client), (Some(77), 90, 5, 10, true));
        assert_eq!(raw.warnings, vec![(11, "warning 11 é".to_owned())]);

        // A foreground status still asks from 10 and receives retained 11+12.
        let foreground = client.status(false).unwrap();
        assert_eq!(
            foreground.warnings,
            vec![
                (11, "warning 11 é".to_owned()),
                (12, "warning 12 é".to_owned()),
            ]
        );
        assert_eq!(delivery_state(&client), (Some(88), 91, 5, 12, true));
        client.observe_warnings(&mut raw);
        assert!(raw.warnings.is_empty(), "late 11 was already observed");
        assert_eq!(raw.busy, Some(999));
        assert_eq!(raw.returned[0].sequence, 89);
        assert_eq!(delivery_state(&client), (Some(88), 91, 5, 12, true));

        // Salvaging a new warning from obsolete control changes only warnings.
        let mut obsolete = cursor_status(999, 89, &[12, 13]);
        client.observe_warnings(&mut obsolete);
        assert_eq!(obsolete.warnings, vec![(13, "warning 13 é".to_owned())]);
        assert_eq!(delivery_state(&client), (Some(88), 91, 5, 13, true));
        client.observe_warnings(&mut obsolete);
        assert!(obsolete.warnings.is_empty());
        assert_eq!(delivery_state(&client), (Some(88), 91, 5, 13, true));
        owner.join().unwrap();
    }

    #[test]
    fn normal_and_serial_watch_still_observe_the_full_status_without_acknowledging() {
        for serial in [false, true] {
            let (client, commands, watch) = client_pair();
            let mut stream = if serial { commands } else { watch };
            let owner = thread::spawn(move || {
                answer_watch(&mut stream, cursor_status(88, 91, &[11, 12]));
            });
            let (version, status) = if serial {
                client.watch_serial(0, true, &Wake::new().unwrap(), lh_testkit::HANG)
            } else {
                client.watch(0, true)
            }
            .unwrap();
            assert_eq!(version, 1);
            assert_eq!(
                status.warnings,
                vec![
                    (11, "warning 11 é".to_owned()),
                    (12, "warning 12 é".to_owned()),
                ]
            );
            assert_eq!(client.current_run(), Some(88));
            assert_eq!(delivery_state(&client), (Some(88), 91, 5, 12, true));
            assert!(client.watch.try_lock().is_ok());
            assert!(client.commands.try_lock().is_ok());
            owner.join().unwrap();
        }
    }

    #[test]
    fn admission_keys_share_a_process_identity_and_never_reuse_ids() {
        let first = admission_key().unwrap();
        let workers: Vec<_> = (0..8).map(|_| std::thread::spawn(admission_key)).collect();
        let mut ids = std::collections::BTreeSet::from([first.id]);
        for worker in workers {
            let key = worker.join().unwrap().unwrap();
            assert_eq!(key.client, first.client);
            assert!(lh_core::input::valid_client(&key.client));
            assert!(key.id > first.id);
            assert!(ids.insert(key.id));
        }
        let last = admission_key().unwrap();
        assert_eq!(last.client, first.client);
        assert!(last.id > *ids.last().unwrap());
    }
}
